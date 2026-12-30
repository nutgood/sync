use super::*;

fn file(inode: u32, birth: u32, size: u64, modified: u32) -> Revision {
    Revision {
        folder: false,
        size,
        identity: format!("{inode}:{birth}:0"),
        // The last change differs after every rename.
        tag: format!("{modified}:5:{}:0:420", modified + inode + size as u32),
        version: None,
    }
}

fn folder(inode: u32, birth: u32) -> Revision {
    Revision {
        folder: true,
        size: 0,
        identity: format!("{inode}:{birth}:0"),
        tag: String::new(),
        version: None,
    }
}

fn found(before: &[(&str, Revision)], after: &[(&str, Revision)]) -> Vec<(String, String)> {
    let previous = before
        .iter()
        .enumerate()
        .map(|(n, (path, external))| {
            let receipt = Receipt {
                path: (*path).into(),
                node: NodeId([n as u8; 16]),
                version: None,
                external: external.clone(),
                digest: [0; 32],
                missing: false,
            };
            (receipt.path.clone(), receipt)
        })
        .collect();
    let disk = after
        .iter()
        .map(|(path, ext)| ((*path).to_owned(), ext.clone()))
        .collect();
    matching(&previous, &disk)
}

fn pair(new: &str, old: &str) -> (String, String) {
    (new.into(), old.into())
}

#[test]
fn a_reused_inode_number_is_not_a_rename() {
    let old = ("A", file(7, 0, 10, 100));
    // Only the last change moved, as after an ordinary rename.
    let mut same = file(7, 0, 10, 100);
    same.tag = "100:5:999:9:420".into();
    assert_eq!(
        found(std::slice::from_ref(&old), &[("B", same.clone())]),
        [pair("B", "A")]
    );
    let mut mode = same.clone();
    mode.tag = "100:5:999:9:384".into();
    let mut nanos = same;
    nanos.tag = "100:6:999:9:420".into();
    for other in [
        file(7, 0, 11, 100),
        file(7, 0, 10, 101),
        mode,
        nanos,
        folder(7, 0),
    ] {
        assert!(found(std::slice::from_ref(&old), &[("B", other)]).is_empty());
    }
    // A creation time is proof, also if the file was edited meanwhile.
    let known = [("A", file(7, 3, 10, 100))];
    assert_eq!(
        found(&known, &[("B", file(7, 3, 99, 200))]),
        [pair("B", "A")]
    );
    assert!(found(&known, &[("B", file(7, 4, 10, 100))]).is_empty());
}

#[test]
fn a_folder_without_a_creation_time_is_known_by_its_files() {
    let before = [
        ("A", folder(1, 0)),
        ("A/in", folder(2, 0)),
        ("A/in/x", file(3, 0, 10, 100)),
        ("A/y", file(4, 0, 20, 100)),
    ];
    // One surviving file is enough, wherever it is inside.
    let after = [
        ("B", folder(1, 0)),
        ("B/new", folder(9, 0)),
        ("B/new/x", file(3, 0, 10, 100)),
        ("B/y", file(4, 0, 21, 300)),
    ];
    assert_eq!(
        found(&before, &after),
        [pair("B", "A"), pair("B/new/x", "A/in/x")]
    );
    // Unrelated contents, or the files went somewhere else.
    for (path, ext) in [
        ("B/x", file(3, 0, 50, 300)),
        ("Bx", file(3, 0, 10, 100)),
        ("C", file(3, 0, 10, 100)),
    ] {
        let moves = found(&before, &[("B", folder(1, 0)), (path, ext)]);
        assert!(!moves.contains(&pair("B", "A")), "{path}");
    }
    // There is nothing to mix up in a folder without files.
    let empty = [("A", folder(1, 0)), ("A/in", folder(2, 0))];
    assert_eq!(
        found(&empty, &[("B", folder(1, 0)), ("B/in", folder(2, 0))]),
        [pair("B", "A"), pair("B/in", "A/in")]
    );
}

#[test]
fn an_ambiguous_identity_is_never_followed() {
    let one = file(5, 6, 1, 1);
    let twice = [("A", one.clone()), ("B", one.clone())];
    assert!(found(&twice, &[("C", one.clone())]).is_empty());
    assert!(found(&[("A", one.clone())], &[("B", one.clone()), ("C", one)]).is_empty());
}
