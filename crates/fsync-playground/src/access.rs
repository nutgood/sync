//! Public parts of signed access decisions. Use the canonical decoder and
//! retain byte counts for protected copies, never the copies themselves.
use fsync_proto::{
    chain::HolderGrant,
    keyring::{
        History, InviteBody, KeyringBody, MemberBody, MemberRecord, MemberWrap, ParentWrap,
        WrapType,
    },
};
use serde_json::{Value, json};

const PREVIEW: usize = 16;

pub fn holders(grants: &[HolderGrant]) -> Value {
    Value::Array(
        grants
            .iter()
            .take(PREVIEW)
            .map(|g| {
                json!({
                    "device":hex::encode(g.device_id.0), "wrapped_bytes":g.wrapped_private.len()
                })
            })
            .collect(),
    )
}

fn copies(wraps: &[MemberWrap]) -> Value {
    Value::Array(
        wraps
            .iter()
            .take(PREVIEW)
            .map(|w| {
                json!({
                    "member":hex::encode(w.member.0), "key_id":hex::encode(w.key_id.0),
                    "generation":w.key_gen, "wrapped_bytes":w.wrapped.len()
                })
            })
            .collect(),
    )
}

fn parent(wrap: &Option<ParentWrap>) -> Value {
    json!(wrap.as_ref().map(|w| json!({
        "key_id":hex::encode(w.mount_key_id.0), "wrapped_bytes":w.wrapped.len()
    })))
}

fn member(record: &MemberRecord, fields: &mut Value) {
    fields["member"] = json!(hex::encode(record.member.0));
    fields["member_kind"] = json!(record.kind.as_str());
    fields["role"] = json!(record.role.as_str());
    fields["first_epoch"] = json!(record.first_epoch);
    fields["key_id"] = json!(hex::encode(record.key_id.0));
    fields["generation"] = json!(record.key_gen);
    fields["inherited"] = json!(record.inherited);
}

pub fn decision(body: &KeyringBody, fields: &mut Value) {
    match body {
        KeyringBody::Genesis(g) => {
            fields["parent"] = json!(g.parent.map(|id| hex::encode(id.0)));
            fields["min_suite"] = json!(g.min_suite);
        }
        KeyringBody::Invite(InviteBody::Create(invite)) => {
            fields["invite_id"] = json!(hex::encode(invite.invite_id.0));
            fields["invitation"] = json!("create");
            fields["role"] = json!(invite.role.as_str());
            fields["with_history"] = json!(invite.with_history);
            if let Some(wraps) = &invite.secret {
                fields["check_copies"] = copies(wraps);
                fields["check_count"] = json!(wraps.len());
            } else {
                fields["check_count"] = json!(0);
            }
        }
        KeyringBody::Invite(InviteBody::Cancel { invite_id }) => {
            fields["invitation"] = json!("cancel");
            fields["invite_id"] = json!(hex::encode(invite_id.0));
        }
        KeyringBody::Member(MemberBody::Add(add)) => {
            fields["action"] = json!("add");
            member(&add.record, fields);
            fields["granted_count"] = json!(add.wraps.len());
            fields["granted"] = Value::Array(add.wraps.iter().take(PREVIEW).map(|w| json!({
                "type":match w.r#type {WrapType::Sek=>"epoch",WrapType::Bridge=>"bridge"},
                "epoch":w.epoch,"wrapped_bytes":w.wrapped.len()
            })).collect());
        }
        KeyringBody::Member(MemberBody::Remove { member }) => {
            fields["action"] = json!("remove");
            fields["member"] = json!(hex::encode(member.0));
        }
        KeyringBody::Member(MemberBody::Change { record }) => {
            fields["action"] = json!("change");
            member(record, fields);
        }
        KeyringBody::AccountKey(a) => {
            fields["key_id"] = json!(hex::encode(a.key_id.0));
            fields["generation"] = json!(a.key_gen);
            fields["chain_len"] = json!(a.chain_len);
        }
        KeyringBody::Epoch(epoch) => {
            fields["epoch"] = json!(epoch.epoch);
            fields["history"] = json!(match &epoch.history {
                None => "first",
                Some(History::Wrap { .. }) => "wrap",
                Some(History::Bridge {
                    wraps, parent_wrap, ..
                }) => {
                    fields["bridge_parent"] = parent(parent_wrap);
                    fields["bridge_count"] = json!(wraps.len());
                    fields["bridge_wraps"] = copies(wraps);
                    "bridge"
                }
            });
            fields["parent_wrap"] = json!(epoch.parent_wrap.is_some());
            fields["parent_copy"] = parent(&epoch.parent_wrap);
            fields["wrap_count"] = json!(epoch.wraps.len());
            fields["wraps"] = copies(&epoch.wraps);
            fields["mount_changed"] = json!(epoch.mount_public.is_some());
            fields["protected_bytes"] = json!({
                "space_tag_key":epoch.stk_wrap.len(),
                "reuse_key":epoch.dk_wrap.len(), "mount_key":epoch.mount_wrap.len()
            });
        }
        _ => {}
    }
}
