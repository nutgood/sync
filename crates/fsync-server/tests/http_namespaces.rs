//! Namespaces, manifests and usage (spec 14.3-14.5, API Namespaces and usage; server.md
//! S-9.12, S-9.5.1, S-10.4).

mod common;

use common::*;
use fsync_proto::chain::Signer;
use fsync_proto::ids::DeviceId;
use fsync_server::store::tables::{self, HeadRow, MemberRow, SpaceRow};
use fsync_server::{ApiError, run_read, run_write};
use serde_json::json;

const NS: &str = "org.example.notes";
/// (account, role, key_id, writer_limit).
type Member = ([u8; 32], &'static str, [u8; 32], Option<u64>);

const URL: &str = "https://notes.example.org/.well-known/fsync-app.json";

/// Inserts a space owned by `owner` with `members` (account, role, key_id,
/// writer_limit), as the keyring component would materialize it.
async fn seed_space(h: &H, space: [u8; 16], ns: &str, owner: [u8; 32], members: Vec<Member>) {
    let ns = ns.to_string();
    run_write(h.srv.server().state().meta.clone(), move |tx| {
        tables::space::T.put(
            tx,
            &tables::space::key(&space),
            &SpaceRow {
                confidentiality: Default::default(),
                namespace: ns.clone(),
                owner,
                parent: None,
                region: "default".into(),
                status: "active".into(),
                created_ms: 0,
                deleted_ms: None,
                min_suite: 1,
            },
        )?;
        tables::space_head::T.put(
            tx,
            &tables::space_head::key(&space),
            &HeadRow {
                seq: 0,
                head: [0; 32],
                oldest_seq: 1,
                keyring_len: 2,
                keyring_hash: [1; 32],
                epoch: 0,
            },
        )?;
        tables::space_by_owner::T.put(
            tx,
            &tables::space_by_owner::key(&owner, &space),
            &tables::Empty {},
        )?;
        tables::ns_spaces::T.add(tx, &tables::ns_spaces::key(&ns), 1)?;
        for (a, role, key, limit) in &members {
            tables::member::T.put(
                tx,
                &tables::member::key(&space, a),
                &MemberRow {
                    kind: "person".into(),
                    role: role.to_string(),
                    checkpointer: false,
                    key_id: Some(*key),
                    inherited: false,
                    expiry_ms: None,
                    writer_limit: *limit,
                    added_n: 0,
                },
            )?;
            tables::account_space::T.put(
                tx,
                &tables::account_space::key(a, &space),
                &tables::Empty {},
            )?;
        }
        Ok::<_, ApiError>(())
    })
    .await
    .unwrap();
}

async fn add_usage(
    h: &H,
    owner: [u8; 32],
    ns: &str,
    space: [u8; 16],
    writer: [u8; 32],
    bytes: i64,
) {
    let ns = ns.to_string();
    run_write(h.srv.server().state().meta.clone(), move |tx| {
        tables::ns_used::T.add(tx, &tables::ns_used::key(&owner, &ns), bytes)?;
        tables::writer_used::T.add(tx, &tables::writer_used::key(&space, &writer), bytes)?;
        Ok::<_, ApiError>(())
    })
    .await
    .unwrap();
}

/// API Namespaces: an invalid name is `invalid_request`; an unknown namespace is not an
/// error (manifest null, defaults, metering account).
#[tokio::test]
async fn namespace_unknown_and_invalid() {
    let h = H::start().await;
    h.get("/v1/namespaces/Org.Bad")
        .await
        .expect(400, "invalid_request");
    h.get("/v1/namespaces/nodots")
        .await
        .expect(400, "invalid_request");
    let v = h.get(&format!("/v1/namespaces/{NS}")).await.ok();
    assert_eq!(v["manifest"], serde_json::Value::Null);
    assert_eq!(v["verified"], false);
    assert_eq!(v["trusted"], false);
    assert_eq!(v["metering"], "account");
    assert_eq!(v["fetched_at"], serde_json::Value::Null);
    assert_eq!(
        v["retention"],
        json!({"versions": [{"keep": "all", "for_days": 30}, {"keep": "daily", "for_days": 365},
                            {"keep": "monthly", "for_days": null}], "trash_days": 30})
    );
    // SI-35: no space in the namespace → the public endpoint never fetches.
    assert!(h.srv.manifests.calls().is_empty());
    let _: fsync_proto::api::NamespaceInfo = serde_json::from_value(v).unwrap();
}

/// spec 14.5 / server.md S-9.12.3: a verified manifest with `metering: none`, a quota and
/// a valid trusted grant is unmetered and trusted; unknown members are preserved; it is
/// used for 24 h (spec 14.4).
#[tokio::test]
async fn namespace_policy_with_grant() {
    let h = H::start().await;
    h.srv
        .set_namespace_policy(
            NS,
            &json!({"namespace": NS, "name": "Notes", "metering": "none", "quota": "5GiB",
                    "x-extension": 1, "retention": {"versions": "none", "trash_days": 3},
                    "grant": {"expires": "2999-12-31", "trusted": true, "sig": "auto"}})
            .to_string(),
        )
        .await;
    let v = h.get(&format!("/v1/namespaces/{NS}")).await.ok();
    assert_eq!(v["verified"], true);
    assert_eq!(v["trusted"], true);
    assert_eq!(v["metering"], "none");
    assert_eq!(v["manifest"]["name"], "Notes");
    assert_eq!(v["manifest"]["x-extension"], 1);
    // spec 8.5: versions none is final, trash 0.
    assert_eq!(v["retention"], json!({"versions": "none", "trash_days": 0}));
    assert!(v["fetched_at"].is_string());
    // 24 h later without a refresh (no space → no fetch): unusable.
    h.advance_secs(86_400);
    let v = h.get(&format!("/v1/namespaces/{NS}")).await.ok();
    assert_eq!(v["manifest"], serde_json::Value::Null);
    assert_eq!(v["metering"], "account");
}

/// spec 14.5: a `none` manifest without a valid grant (tampered, expired, missing) or
/// without a quota is metered `account`; a manifest naming another namespace is not
/// verified.
#[tokio::test]
async fn namespace_policy_rejections() {
    let h = H::start().await;
    let cases = [
        json!({"namespace": NS, "name": "N", "metering": "none", "quota": "5GiB"}),
        json!({"namespace": NS, "name": "N", "metering": "none",
               "grant": {"expires": "2999-12-31", "sig": "auto"}}),
        json!({"namespace": NS, "name": "N", "metering": "none", "quota": "5GiB",
               "grant": {"expires": "2000-01-01", "sig": "auto"}}),
        json!({"namespace": "org.example.other", "name": "N", "metering": "none", "quota": "5GiB",
               "grant": {"expires": "2999-12-31", "sig": "auto"}}),
    ];
    for c in cases {
        h.srv.set_namespace_policy(NS, &c.to_string()).await;
        let v = h.get(&format!("/v1/namespaces/{NS}")).await.ok();
        assert_eq!(v["metering"], "account", "{c}");
        assert_eq!(v["trusted"], false);
    }
    // Tampered after signing.
    let signed = fsync_server::testing::sign_auto_grant(
        &json!({"namespace": NS, "name": "N", "metering": "none", "quota": "5GiB",
                "grant": {"expires": "2999-12-31", "sig": "auto"}})
        .to_string(),
    )
    .unwrap();
    h.srv
        .set_namespace_policy(NS, &signed.replace("5GiB", "6GiB"))
        .await;
    let v = h.get(&format!("/v1/namespaces/{NS}")).await.ok();
    assert_eq!(v["metering"], "account");
    assert_eq!(v["verified"], true);
}

/// server.md S-9.12.2: namespaces with spaces are fetched through the pluggable fetcher
/// when stale; failures are retried no sooner than 1 h; the refresh worker refetches
/// after 23 h.
#[tokio::test]
async fn manifest_fetching() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    seed_space(
        &h,
        [1; 16],
        NS,
        a.id,
        vec![(a.id, "owner", a.primary_key_id().0, None)],
    )
    .await;
    h.srv.manifests.set_status(URL, 500);
    let v = h.get(&format!("/v1/namespaces/{NS}")).await.ok();
    assert_eq!(v["manifest"], serde_json::Value::Null);
    assert_eq!(h.srv.manifests.calls(), vec![URL.to_string()]);
    // Within the hour: no new attempt.
    h.srv
        .manifests
        .set(URL, json!({"namespace": NS, "name": "Notes"}).to_string());
    h.advance_secs(1800);
    h.get(&format!("/v1/namespaces/{NS}")).await.ok();
    assert_eq!(h.srv.manifests.calls().len(), 1);
    h.advance_secs(1800);
    let v = h.get(&format!("/v1/namespaces/{NS}")).await.ok();
    assert_eq!(h.srv.manifests.calls().len(), 2);
    assert_eq!(v["manifest"]["name"], "Notes");
    assert_eq!(v["verified"], true);
    // Fresh: no refetch; after 23 h the worker refetches.
    h.srv.run_maintenance_once().await;
    assert_eq!(h.srv.manifests.calls().len(), 2);
    h.srv
        .manifests
        .set(URL, json!({"namespace": NS, "name": "Notes 2"}).to_string());
    h.advance_secs(23 * 3600);
    h.srv.run_maintenance_once().await;
    assert_eq!(h.srv.manifests.calls().len(), 3);
    let v = h.get(&format!("/v1/namespaces/{NS}")).await.ok();
    assert_eq!(v["manifest"]["name"], "Notes 2");
    // 404 means "no manifest".
    h.srv.manifests.remove(URL);
    h.advance_secs(23 * 3600);
    let v = h.get(&format!("/v1/namespaces/{NS}")).await.ok();
    assert_eq!(v["manifest"], serde_json::Value::Null);
    assert!(v["fetched_at"].is_string());
}

/// API `GET /v1/me/usage` / server.md S-10.4.2, SI-45: unmetered namespaces have a row
/// but do not count toward `used`; quota from the plan or the test override; namespace
/// caps from the verified manifest.
#[tokio::test]
async fn me_usage() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let s = h.session(&a).await;
    let free = "org.example.music";
    h.srv
        .set_namespace_policy(
            free,
            &json!({"namespace": free, "name": "Music", "metering": "none", "quota": "50GiB",
                    "grant": {"expires": "2999-12-31", "sig": "auto"}})
            .to_string(),
        )
        .await;
    seed_space(
        &h,
        [1; 16],
        NS,
        a.id,
        vec![(a.id, "owner", a.primary_key_id().0, None)],
    )
    .await;
    seed_space(
        &h,
        [2; 16],
        free,
        a.id,
        vec![(a.id, "owner", a.primary_key_id().0, None)],
    )
    .await;
    add_usage(&h, a.id, NS, [1; 16], a.id, 1000).await;
    add_usage(&h, a.id, free, [2; 16], a.id, 7000).await;
    let v = h.sget(&s, "/v1/me/usage").await.ok();
    assert_eq!(v["account"]["used"], 1000);
    assert_eq!(v["account"]["reserved"], 0);
    assert_eq!(v["account"]["plan"], "standard");
    assert_eq!(v["account"]["quota"], 100u64 << 30);
    let rows = v["namespaces"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let music = rows.iter().find(|r| r["namespace"] == free).unwrap();
    assert_eq!(music["metering"], "none");
    assert_eq!(music["used"], 7000);
    assert_eq!(music["quota"], 50u64 << 30);
    let notes = rows.iter().find(|r| r["namespace"] == NS).unwrap();
    assert_eq!(notes["quota"], serde_json::Value::Null);
    let _: fsync_proto::api::Usage = serde_json::from_value(v).unwrap();
    h.srv.set_account_quota(a.id, 12345).await;
    assert_eq!(
        h.sget(&s, "/v1/me/usage").await.ok()["account"]["quota"],
        12345
    );
    h.get("/v1/me/usage").await.expect(401, "unauthorized");
}

/// API `GET /v1/me/usage`: a device that holds only a key of its own sees rows only for
/// namespaces of spaces it can list.
#[tokio::test]
async fn me_usage_limited_for_non_primary_devices() {
    let h = H::start().await;
    let mut a = h.create_person("a@x.org").await;
    let s = h.session(&a).await;
    // Second device with its own app key.
    let d2 = Dev::new();
    let e = a.entry(
        enroll_body(&d2),
        Signer::Device(DeviceId(a.dev.id)),
        &a.dev.sig,
    );
    h.append(&s, &mut a, e).await.ok();
    let body = add_key_body(&d2.id);
    let app_key = match &body {
        fsync_proto::chain::ChainBody::AddKey(b) => b.key_id.0,
        _ => unreachable!(),
    };
    let e = a.entry(body, Signer::Device(DeviceId(d2.id)), &d2.sig);
    h.append(&s, &mut a, e).await.ok();
    seed_space(&h, [1; 16], NS, a.id, vec![(a.id, "owner", app_key, None)]).await;
    seed_space(
        &h,
        [2; 16],
        "org.other.app",
        a.id,
        vec![(a.id, "owner", a.primary_key_id().0, None)],
    )
    .await;
    add_usage(&h, a.id, NS, [1; 16], a.id, 10).await;
    add_usage(&h, a.id, "org.other.app", [2; 16], a.id, 20).await;
    let s2 = h
        .session_for(&a.id, &d2, Some(h.srv.issue_id_token("a@x.org")))
        .await;
    let v = h.sget(&s2, "/v1/me/usage").await.ok();
    let names: Vec<&str> = v["namespaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["namespace"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec![NS]);
    let v = h.sget(&s, "/v1/me/usage").await.ok();
    assert_eq!(v["namespaces"].as_array().unwrap().len(), 2);
}

/// API `GET /v1/spaces/{id}/usage` / server.md S-10.4.3 and the S-8 authorization
/// helper: admin only (`not_admin`), members only (`not_member`), key held
/// (`key_not_held`), deleted/unknown → `not_found`; one row per writer with its limit.
#[tokio::test]
async fn space_usage_and_authorization() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    let b = h.create_person("b@x.org").await;
    let c = h.create_person("c@x.org").await;
    let d = h.create_person("d@x.org").await;
    let space = [7u8; 16];
    seed_space(
        &h,
        space,
        NS,
        a.id,
        vec![
            (a.id, "owner", a.primary_key_id().0, None),
            (b.id, "writer", b.primary_key_id().0, Some(5000)),
            (d.id, "admin", [9; 32], None), // a key d does not hold
        ],
    )
    .await;
    add_usage(&h, a.id, NS, space, b.id, 1234).await;
    let path = format!("/v1/spaces/{}/usage", hex::encode(space));
    let sa = h.session(&a).await;
    let v = h.sget(&sa, &path).await.ok();
    let mut expected = vec![
        json!({"account_id": a.hex(), "bytes": 0, "limit": null}),
        json!({"account_id": b.hex(), "bytes": 1234, "limit": 5000}),
        json!({"account_id": d.hex(), "bytes": 0, "limit": null}),
    ];
    expected.sort_by(|x, y| x["account_id"].as_str().cmp(&y["account_id"].as_str()));
    assert_eq!(v["writers"], json!(expected));
    let sb = h.session(&b).await;
    h.sget(&sb, &path).await.expect(403, "not_admin");
    let sc = h.session(&c).await;
    h.sget(&sc, &path).await.expect(403, "not_member");
    let sd = h.session(&d).await;
    h.sget(&sd, &path).await.expect(403, "key_not_held");
    h.sget(&sa, &format!("/v1/spaces/{}/usage", "00".repeat(16)))
        .await
        .expect(404, "not_found");
    h.sget(&sa, "/v1/spaces/zz/usage")
        .await
        .expect(400, "invalid_request");
    // Deleted spaces are not found.
    run_write(h.srv.server().state().meta.clone(), move |tx| {
        let k = tables::space::key(&space);
        let mut r = tables::space::T.get(tx, &k)?.unwrap();
        r.status = "deleted".into();
        tables::space::T.put(tx, &k, &r)?;
        Ok::<_, ApiError>(())
    })
    .await
    .unwrap();
    h.sget(&sa, &path).await.expect(404, "not_found");
}

/// spec 14.2 Reset / SI-34: 30 days after a reset takes effect, the account's spaces are
/// marked deleted (and `ns_spaces` decremented).
#[tokio::test]
async fn reset_deletes_spaces_after_30_days() {
    let h = H::start().await;
    let a = h.create_person("a@x.org").await;
    seed_space(
        &h,
        [3; 16],
        NS,
        a.id,
        vec![(a.id, "owner", a.primary_key_id().0, None)],
    )
    .await;
    h.post_json(
        "/v1/me/reset",
        &json!({"id_token": h.srv.issue_id_token("a@x.org")}),
    )
    .await
    .ok();
    h.advance_secs(7 * 86_400 + 1);
    h.srv.run_maintenance_once().await;
    let st = |h: &H| {
        let meta = h.srv.server().state().meta.clone();
        async move {
            run_read(meta, |tx| {
                let s = tables::space::T
                    .get(tx, &tables::space::key(&[3; 16]))?
                    .unwrap();
                let n = tables::ns_spaces::T.get(tx, &tables::ns_spaces::key(NS))?;
                Ok::<_, ApiError>((s.status, n))
            })
            .await
            .unwrap()
        }
    };
    assert_eq!(st(&h).await, ("active".to_string(), 1));
    h.advance_secs(30 * 86_400);
    h.srv.run_maintenance_once().await;
    assert_eq!(st(&h).await, ("deleted".to_string(), 0));
}
