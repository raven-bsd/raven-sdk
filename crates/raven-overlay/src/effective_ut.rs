// SPDX-License-Identifier: BSD-3-Clause
use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

#[derive(Clone)]
struct TestNode {
    entry: SourceEntry,
    link: Option<String>,
    children: Vec<String>,
    fail_lstat: bool,
    fail_read_dir: bool,
}

struct TestSource {
    nodes: BTreeMap<String, TestNode>,
    cycle_dir: Option<u64>,
    lstat_calls: usize,
    read_dir_calls: usize,
}

impl TestSource {
    fn new() -> Self {
        Self {
            nodes: BTreeMap::new(),
            cycle_dir: None,
            lstat_calls: 0,
            read_dir_calls: 0,
        }
    }

    fn metadata(mode: u16, size: u64, ino: u64) -> EntryMetadata {
        EntryMetadata {
            mode,
            uid: 0,
            gid: 0,
            mtime: Timespec { sec: 1, nsec: 2 },
            size,
            ino: Some(ino),
            nlink: 1,
            blocks: if size > 0 { size.div_ceil(512) } else { 0 },
        }
    }

    fn add_dir(&mut self, path: &str, ino: u64) {
        if let Some(parent) = parent_path(path) {
            let name = path.rsplit('/').next().unwrap();
            if let Some(entry) = self.nodes.get_mut(&parent) {
                entry.children.push(name.to_owned());
                entry.children.sort();
            }
        }
        self.nodes.insert(
            path.to_owned(),
            TestNode {
                entry: SourceEntry {
                    kind: EntryKind::Directory,
                    metadata: Self::metadata(0o755, 512, ino),
                },
                link: None,
                children: Vec::new(),
                fail_lstat: false,
                fail_read_dir: false,
            },
        );
    }

    fn add_file(&mut self, path: &str, size: u64, ino: u64, mode: u16) {
        let name = path.rsplit('/').next().unwrap();
        let parent = parent_path(path).unwrap();
        if let Some(entry) = self.nodes.get_mut(&parent) {
            entry.children.push(name.to_owned());
            entry.children.sort();
        }
        self.nodes.insert(
            path.to_owned(),
            TestNode {
                entry: SourceEntry {
                    kind: EntryKind::File,
                    metadata: Self::metadata(mode, size, ino),
                },
                link: None,
                children: Vec::new(),
                fail_lstat: false,
                fail_read_dir: false,
            },
        );
    }

    fn add_symlink(&mut self, path: &str, target: &str, ino: u64) {
        let name = path.rsplit('/').next().unwrap();
        let parent = parent_path(path).unwrap();
        if let Some(entry) = self.nodes.get_mut(&parent) {
            entry.children.push(name.to_owned());
            entry.children.sort();
        }
        self.nodes.insert(
            path.to_owned(),
            TestNode {
                entry: SourceEntry {
                    kind: EntryKind::Symlink,
                    metadata: Self::metadata(0o777, target.len() as u64, ino),
                },
                link: Some(target.to_owned()),
                children: Vec::new(),
                fail_lstat: false,
                fail_read_dir: false,
            },
        );
    }
}

impl GuestSource for TestSource {
    fn lstat(&mut self, path: &str) -> Result<Option<SourceEntry>, String> {
        self.lstat_calls += 1;
        if let Some(ino) = self.cycle_dir
            && path.contains("loop")
        {
            return Ok(Some(SourceEntry {
                kind: EntryKind::Directory,
                metadata: TestSource::metadata(0o755, 512, ino),
            }));
        }
        let Some(node) = self.nodes.get(path) else {
            return Ok(None);
        };
        if node.fail_lstat {
            return Err(format!("inaccessible {path}"));
        }
        Ok(Some(node.entry.clone()))
    }

    fn read_dir(&mut self, path: &str) -> Result<Vec<String>, String> {
        self.read_dir_calls += 1;
        if self.cycle_dir.is_some() && path.contains("loop") {
            return Ok(vec!["next".into()]);
        }
        let Some(node) = self.nodes.get(path) else {
            return Err(format!("{path} does not exist"));
        };
        if node.fail_read_dir {
            return Err(format!("inaccessible directory {path}"));
        }
        Ok(node.children.clone())
    }

    fn read_link(&mut self, path: &str) -> Result<String, String> {
        self.nodes
            .get(path)
            .and_then(|node| node.link.clone())
            .ok_or_else(|| format!("{path} is not a link"))
    }
}

fn basic_source() -> TestSource {
    let mut source = TestSource::new();
    source.add_dir("/", 1);
    source.add_dir("/etc", 2);
    source.add_file("/etc/base.conf", 5, 3, 0o644);
    source.add_dir("/var", 4);
    source.add_dir("/var/base", 5);
    source.add_file("/var/base/keep", 4, 6, 0o644);
    source.add_file("/var/base/old", 3, 7, 0o644);
    source
}

fn overlay_entry(
    path: &str,
    kind: EntryKind,
    origin: EntryOrigin,
    metadata: EntryMetadata,
    pending: PendingState,
    prior: Option<EffectiveEntry>,
) -> EffectiveEntry {
    EffectiveEntry {
        path: path.to_owned(),
        kind,
        origin,
        metadata,
        pending,
        prior: prior.map(Box::new),
        host: None,
        link: None,
        sha256: None,
        elf: None,
        reason: None,
    }
}

#[test]
fn synthetic_source_and_two_overlays_have_stable_unique_entries() {
    let source = basic_source();
    let mut tree = EffectiveTree::new(source);
    let root_calls_before = tree.source().read_dir_calls;
    let lookup = tree.lookup("/etc/base.conf").unwrap().unwrap();
    assert_eq!(lookup.origin, EntryOrigin::Base);
    assert_eq!(lookup.metadata.mode, 0o644);
    assert_eq!(
        tree.source().read_dir_calls,
        root_calls_before,
        "lookup must not eagerly read directories"
    );

    let overlay1 = EntryOrigin::Overlay {
        index: 1,
        root: PathBuf::from("/overlays/one"),
    };
    let overlay2 = EntryOrigin::Overlay {
        index: 2,
        root: PathBuf::from("/overlays/two"),
    };
    let base_file = tree.lookup("/etc/base.conf").unwrap().unwrap();
    let mut hello1 = overlay_entry(
        "/etc/hello",
        EntryKind::File,
        overlay1.clone(),
        EntryMetadata {
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: Timespec { sec: 10, nsec: 0 },
            size: 10,
            ino: None,
            nlink: 1,
            blocks: 1,
        },
        PendingState::Added,
        None,
    );
    hello1.sha256 = Some("one".into());
    tree.put_entry(hello1).unwrap();
    let replaced = overlay_entry(
        "/etc/base.conf",
        EntryKind::File,
        overlay1,
        EntryMetadata {
            mode: 0o600,
            uid: 0,
            gid: 0,
            mtime: Timespec { sec: 11, nsec: 0 },
            size: 6,
            ino: None,
            nlink: 1,
            blocks: 1,
        },
        PendingState::Replaced,
        Some(base_file),
    );
    tree.put_entry(replaced).unwrap();
    tree.put_entry(overlay_entry(
        "/usr",
        EntryKind::Directory,
        overlay2.clone(),
        EntryMetadata {
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: Timespec::default(),
            size: 512,
            ino: None,
            nlink: 1,
            blocks: 1,
        },
        PendingState::Added,
        None,
    ))
    .unwrap();
    let previous_hello = tree.lookup("/etc/hello").unwrap().unwrap();
    tree.put_entry(overlay_entry(
        "/etc/hello",
        EntryKind::File,
        overlay2.clone(),
        EntryMetadata {
            mode: 0o750,
            uid: 0,
            gid: 0,
            mtime: Timespec { sec: 20, nsec: 0 },
            size: 20,
            ino: None,
            nlink: 1,
            blocks: 1,
        },
        PendingState::Added,
        Some(previous_hello),
    ))
    .unwrap();

    let first = tree.list(None).unwrap();
    let second = tree.list(None).unwrap();
    assert_eq!(first, second);
    let paths: Vec<&str> = first.iter().map(|entry| entry.path.as_str()).collect();
    let unique: BTreeSet<&str> = paths.iter().copied().collect();
    assert_eq!(paths.len(), unique.len());
    let mut sorted = paths.clone();
    sorted.sort();
    assert_eq!(paths, sorted);

    let hello = first
        .iter()
        .find(|entry| entry.path == "/etc/hello")
        .unwrap();
    assert_eq!(hello.origin, overlay2);
    assert_eq!(hello.metadata.size, 20);
    assert_eq!(hello.metadata.mode, 0o750);
    assert_eq!(hello.pending, PendingState::Added);
    assert_eq!(hello.prior.as_ref().unwrap().metadata.size, 10);
    let replaced = first
        .iter()
        .find(|entry| entry.path == "/etc/base.conf")
        .unwrap();
    assert_eq!(replaced.origin.overlay_index(), Some(1));
    assert_eq!(replaced.metadata.mode, 0o600);
    assert_eq!(replaced.pending, PendingState::Replaced);
    let base_dir = first.iter().find(|entry| entry.path == "/etc").unwrap();
    assert_eq!(base_dir.origin, EntryOrigin::Base);
    assert_eq!(base_dir.metadata.mode, 0o755);
    assert_eq!(base_dir.pending, PendingState::Unchanged);

    let children = tree.children("/etc", None).unwrap();
    let names: Vec<&str> = children.iter().map(|entry| entry.path.as_str()).collect();
    assert_eq!(names, ["/etc/base.conf", "/etc/hello"]);
    assert!(tree.source().read_dir_calls > root_calls_before);
}

#[test]
fn link_removal_does_not_traverse_and_errors_are_bounded() {
    let mut source = basic_source();
    source.add_dir("/outside", 20);
    source.add_file("/outside/secret", 6, 21, 0o600);
    source.add_symlink("/link", "/outside", 22);
    let mut tree = EffectiveTree::new(source);
    assert_eq!(tree.read_link("/link").unwrap(), "/outside");
    assert!(matches!(
        tree.lookup("/link/secret"),
        Err(TreeError::NotDirectory { .. })
    ));
    assert!(matches!(
        tree.remove_path(
            "/link/secret",
            RemovalKind::Any,
            EntryOrigin::Interactive,
            None,
            None
        ),
        Err(TreeError::NotDirectory { .. })
    ));
    let outcome = tree
        .remove_path(
            "/link",
            RemovalKind::Any,
            EntryOrigin::Interactive,
            Some("delete link".into()),
            None,
        )
        .unwrap();
    assert_eq!(outcome.entries.len(), 1);
    assert_eq!(outcome.entries[0].path, "/link");
    assert!(!outcome.entries[0].cancelled_addition);
    assert!(tree.lookup("/link").unwrap().is_none());
    assert!(tree.tombstone("/link").is_some());
    assert!(tree.lookup("/outside/secret").unwrap().is_some());
    assert!(matches!(
        tree.remove_path(
            "/etc/../outside",
            RemovalKind::Any,
            EntryOrigin::Interactive,
            None,
            None
        ),
        Err(TreeError::InvalidPath(_))
    ));

    // Inaccessible source data fails with an explicit error.
    let mut broken = basic_source();
    broken.nodes.get_mut("/etc").unwrap().fail_read_dir = true;
    let mut tree = EffectiveTree::new(broken);
    assert!(matches!(tree.list(None), Err(TreeError::Source(_))));
    assert!(matches!(
        tree.children("/etc", None),
        Err(TreeError::Source(_))
    ));
    let mut broken = basic_source();
    broken.nodes.get_mut("/etc/base.conf").unwrap().fail_lstat = true;
    let mut tree = EffectiveTree::new(broken);
    assert!(matches!(
        tree.lookup("/etc/base.conf"),
        Err(TreeError::Source(_))
    ));

    // Cyclic directories are detected by inode ancestry rather than recursing forever.
    let mut cyclic = TestSource::new();
    cyclic.add_dir("/", 1);
    cyclic.cycle_dir = Some(42);
    cyclic
        .nodes
        .get_mut("/")
        .unwrap()
        .children
        .push("loop".into());
    let mut tree = EffectiveTree::new(cyclic);
    assert!(matches!(tree.list(None), Err(TreeError::Cycle { .. })));

    // Depth limit bounds deep trees.
    let mut deep = TestSource::new();
    deep.add_dir("/", 1);
    deep.add_dir("/a", 2);
    deep.add_dir("/a/b", 3);
    let mut tree = EffectiveTree::with_limits(
        deep,
        TreeLimits {
            max_depth: 1,
            max_entries: 100,
        },
    );
    assert!(matches!(
        tree.list(None),
        Err(TreeError::DepthExceeded { .. })
    ));

    // Cancellation is observed deterministically.
    let cancel = AtomicBool::new(true);
    let mut tree = EffectiveTree::new(basic_source());
    assert_eq!(tree.list(Some(&cancel)), Err(TreeError::Cancelled));
}

#[test]
fn delete_and_undo_restore_nested_and_overlay_only_entries() {
    let mut source = basic_source();
    source.add_dir("/var/newdir", 30);
    // Source should not contain the overlay-only directory; remove it again.
    source.nodes.remove("/var/newdir");
    if let Some(var) = source.nodes.get_mut("/var") {
        var.children.retain(|name| name != "newdir");
    }
    let mut tree = EffectiveTree::new(source);
    let overlay = EntryOrigin::Overlay {
        index: 1,
        root: PathBuf::from("/overlay"),
    };
    let base_old = tree.lookup("/var/base/old").unwrap().unwrap();
    tree.put_entry(overlay_entry(
        "/var/base/old",
        EntryKind::File,
        overlay.clone(),
        EntryMetadata {
            mode: 0o640,
            uid: 0,
            gid: 0,
            mtime: Timespec { sec: 50, nsec: 0 },
            size: 9,
            ino: None,
            nlink: 1,
            blocks: 1,
        },
        PendingState::Replaced,
        Some(base_old),
    ))
    .unwrap();
    tree.put_entry(overlay_entry(
        "/var/newdir",
        EntryKind::Directory,
        overlay.clone(),
        EntryMetadata {
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: Timespec::default(),
            size: 512,
            ino: None,
            nlink: 1,
            blocks: 1,
        },
        PendingState::Added,
        None,
    ))
    .unwrap();
    tree.put_entry(overlay_entry(
        "/var/newdir/only",
        EntryKind::File,
        overlay,
        EntryMetadata {
            mode: 0o644,
            uid: 0,
            gid: 0,
            mtime: Timespec::default(),
            size: 4,
            ino: None,
            nlink: 1,
            blocks: 1,
        },
        PendingState::Added,
        None,
    ))
    .unwrap();

    let before_nodes = tree.list_with_tombstones(None).unwrap();
    let before_pending: Vec<(String, PendingState)> = before_nodes
        .iter()
        .map(|node| (node.path().to_owned(), node.pending_state()))
        .collect();

    let base_delete = tree
        .remove_path(
            "/var/base",
            RemovalKind::Directory,
            EntryOrigin::Interactive,
            Some("remove base tree".into()),
            None,
        )
        .unwrap();
    let removed_paths: Vec<&str> = base_delete
        .entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    assert_eq!(
        removed_paths,
        ["/var/base/keep", "/var/base/old", "/var/base"]
    );
    assert!(
        base_delete
            .entries
            .iter()
            .all(|entry| !entry.cancelled_addition)
    );
    let old_tombstone = tree.tombstone("/var/base/old").unwrap();
    assert!(!old_tombstone.cancelled_addition);
    assert_eq!(old_tombstone.metadata.size, 9);
    let prior = old_tombstone.prior.unwrap();
    assert_eq!(prior.pending, PendingState::Replaced);
    assert_eq!(prior.prior.as_ref().unwrap().metadata.size, 3);

    let overlay_delete = tree
        .remove_path(
            "/var/newdir",
            RemovalKind::Directory,
            EntryOrigin::Interactive,
            Some("remove overlay tree".into()),
            None,
        )
        .unwrap();
    assert_eq!(overlay_delete.entries.len(), 2);
    assert!(
        overlay_delete
            .entries
            .iter()
            .all(|entry| entry.cancelled_addition)
    );
    assert!(tree.lookup("/var/newdir").unwrap().is_none());
    assert!(tree.lookup("/var/newdir/only").unwrap().is_none());
    assert!(tree.tombstone("/var/newdir").unwrap().cancelled_addition);
    assert_eq!(tree.tombstones().len(), 5);
    let child_nodes = tree.children_with_tombstones("/var/newdir", None).unwrap();
    assert_eq!(child_nodes.len(), 1);
    assert_eq!(child_nodes[0].pending_state(), PendingState::Deleted);

    assert!(tree.undo());
    assert!(tree.lookup("/var/newdir/only").unwrap().is_some());
    assert!(tree.lookup("/var/newdir").unwrap().is_some());
    assert!(tree.lookup("/var/base").unwrap().is_none());
    assert!(tree.undo());
    let after_nodes = tree.list_with_tombstones(None).unwrap();
    let after_pending: Vec<(String, PendingState)> = after_nodes
        .iter()
        .map(|node| (node.path().to_owned(), node.pending_state()))
        .collect();
    assert_eq!(before_nodes, after_nodes);
    assert_eq!(before_pending, after_pending);
    assert!(tree.tombstones().is_empty());
    assert!(!tree.undo());
}
