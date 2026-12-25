use super::*;
use crate::from_slice;

fn declaration() -> Statement {
    Statement {
        minimum: VERSION,
        library: LibraryId([2; 16]),
        author: Author {
            account: AccountId([3; 32]),
            device: DeviceId([4; 16]),
            chain_length: 1,
            chain_hash: crate::ids::EntryHash([11; 32]),
        },
        operation: RefId([5; 16]),
        policy: Head::ZERO.advance(Hash32([1; 32])).unwrap(),
        expires_ms: 42,
        action: Action::Declare(Policy {
            id: RefId([6; 16]),
            access: Access::Index,
            fields: vec![],
        }),
    }
}

#[test]
fn every_header_and_disclosure_is_signed() {
    let key = SigKeyPair::generate().unwrap();
    let signed = declaration().sign(&key).unwrap();
    let mut bytes = signed.to_cbor();
    assert_eq!(from_slice::<Signed>(&bytes).unwrap(), signed);
    assert!(signed.verify(key.public_key()));
    bytes.push(0);
    assert!(from_slice::<Signed>(&bytes).is_err());
    for field in 0..7 {
        let mut copy = signed.clone();
        let s = &mut copy.statement;
        match field {
            0 => s.minimum += 1,
            1 => s.library.0[0] += 1,
            2 => s.author.device.0[0] += 1,
            3 => s.operation.0[0] += 1,
            4 => s.policy.sequence += 1,
            5 => s.expires_ms += 1,
            _ => {
                if let Action::Declare(p) = &mut s.action {
                    p.access = Access::ReadCurrent
                }
            }
        }
        assert!(!copy.verify(key.public_key()));
    }
    let mut newer = declaration();
    newer.minimum += 1;
    assert!(!newer.sign(&key).unwrap().verify(key.public_key()));
}

#[test]
fn reject_invented_fields_and_noncanonical_encodings() {
    let id = RefId([7; 16]);
    let mut p = Policy {
        id,
        access: Access::Index,
        fields: vec![],
    };
    let mut v = Value {
        field: id,
        value: -5,
    };
    assert!(!p.accepts(&[v.clone()]));
    p.fields.push(Field {
        id,
        low: -5,
        high: 100,
        comparison: Comparison::Ordered,
    });
    assert!(p.accepts(std::slice::from_ref(&v)));
    assert!(!p.accepts(&[v.clone(), v.clone()]));
    v.value = 101;
    assert!(!p.accepts(&[v]));
    assert!(from_slice::<Access>(&[2]).is_err());
    assert!(from_slice::<Access>(&[0x18, 1]).is_err());
    assert!(from_slice::<Action>(&[0x82, 0x18, 0x7f, 0x80]).is_err());
    let mut bytes = p.to_cbor();
    bytes[0] = 0x84;
    bytes.push(0);
    assert!(from_slice::<Policy>(&bytes).is_err());
}

#[test]
fn filtered_branches_cover_odd_trees_without_other_ids() {
    let mut leaves = Vec::new();
    for n in 1..=39 {
        leaves.push(committed(&[n]));
        let expected = root(&leaves);
        let raw: Vec<_> = leaves.iter().map(|h| h.0).collect();
        assert_eq!(expected.0, crate::log::merkle_root(&raw));
        assert!(Branch::prove(&leaves, leaves.len()).is_none());
        for (i, leaf) in leaves.iter().enumerate() {
            let mut b = Branch::prove(&leaves, i).unwrap();
            assert!(b.verifies(*leaf, expected));
            assert!(!b.verifies(Hash32::default(), expected));
            b.siblings.push(*leaf);
            assert!(!b.verifies(*leaf, expected));
            b.siblings.clear();
            if n > 1 {
                assert!(!b.verifies(*leaf, expected));
            }
        }
    }
}

#[test]
fn batched_paths_match_individual_proofs() {
    for count in 0..=67 {
        let leaves = (0..count).map(|i| committed(&[i])).collect::<Vec<_>>();
        let (same, paths) = Branch::prove_all(&leaves).unwrap();
        assert_eq!(same, root(&leaves));
        assert_eq!(paths.len(), leaves.len());
        for (i, path) in paths.into_iter().enumerate() {
            assert_eq!(path, Branch::prove(&leaves, i).unwrap());
            assert!(path.verifies(leaves[i], same));
        }
    }
}

#[test]
fn coverage_binds_epochs_and_both_maps_even_after_last_link() {
    let id = RefId([12; 16]);
    let h = Hash32([1; 32]);
    let alpha = Epoch {
        space: SpaceId([8; 16]),
        length: 3,
        hash: h,
        epoch: 2,
    };
    let beta = Epoch {
        space: SpaceId([9; 16]),
        ..alpha.clone()
    };
    let rows = || {
        let mut c = Coverage::default();
        assert!(c.collection(id, h));
        assert!(c.direct(id, h));
        assert!(c.link(id, h, h, h));
        assert!(c.object(id, h));
        assert!(c.object(id, h));
        c
    };
    let (checkpoint, w) = Coverage::checkpoint(
        8,
        [(beta.clone(), Coverage::default()), (alpha.clone(), rows())],
    )
    .unwrap();
    let mut c = rows();
    assert!(c.verifies(&alpha, &w[0], &checkpoint));
    assert!(!c.verifies(&beta, &w[0], &checkpoint));
    assert!(Coverage::default().verifies(&beta, &w[1], &checkpoint));
    assert!(!Coverage::default().verifies(&alpha, &w[0], &checkpoint));
    assert!(!c.object(id, Hash32::default()));
    assert!(!c.verifies(&alpha, &w[0], &checkpoint));
    let mut c = rows();
    assert!(!c.link(id, h, h, Hash32::default()));
    assert!(!c.verifies(&alpha, &w[0], &checkpoint));
    let mut tampered = w[0].clone();
    tampered.heads = w[1].heads.clone();
    assert!(!rows().verifies(&alpha, &tampered, &checkpoint));
}
