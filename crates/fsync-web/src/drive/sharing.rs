use fsync_client::{
    AccountStatus, Delivery, Error, LinkRights, MemberKind, Role, ShareOptions, safety_number,
};
use serde_json::{Value, json};

use super::{Command, Drive, NAMESPACE};

fn local_name(email: &str) -> &str {
    email.strip_suffix("@drive.invalid").unwrap_or(email)
}

fn validate_role(role: Role) -> Result<(), Error> {
    if matches!(role, Role::Reader | Role::Writer) {
        Ok(())
    } else {
        Err(Error::InvalidArgument(
            "Choose reader or writer access.".into(),
        ))
    }
}

impl Drive {
    // The Sync server already owns /invite/{id}. /join/{id} serves the Drive UI.
    fn invite_url(&self, url: &str) -> Result<String, Error> {
        let tail = url
            .strip_prefix(&format!("{}/join/", self.web_origin))
            .filter(|s| s.contains('#'))
            .ok_or_else(|| {
                Error::InvalidArgument("Use the complete invitation from this host.".into())
            })?;
        Ok(format!("{}/invite/{tail}", self.origin))
    }

    // Rewrite only a verified prefix. The secret stays in the URL fragment.
    fn browser_link(&self, url: &str) -> Result<String, Error> {
        for (api, ui) in [("link", "link"), ("invite", "join")] {
            if let Some(tail) = url.strip_prefix(&format!("{}/{api}/", self.origin)) {
                return Ok(format!("{}/{ui}/{tail}", self.web_origin));
            }
        }
        Err(Error::InvalidArgument(
            "This link belongs to a different Sync server.".into(),
        ))
    }

    pub(super) async fn sharing(&self, cmd: Command) -> Result<Value, Error> {
        use Command::*;
        let sync = self.device()?;
        let AccountStatus::Ready { account_id, .. } = sync.account_status() else {
            return Err(Error::NoAccount);
        };
        match cmd {
            ShareLink { space, node } => {
                let link = self
                    .node(space, node)
                    .await?
                    .create_saved_link(LinkRights::Read)
                    .await?;
                return Ok(
                    json!({"url":self.browser_link(&link.url)?, "space":link.space_id, "member":link.member}),
                );
            }
            Access { space } => {
                let target = self.space(space).await?;
                let mut members = vec![];
                let mut invites = vec![];
                for m in target.members().await? {
                    let is_link = m.kind == MemberKind::Link;
                    let saved = if is_link {
                        target
                            .saved_link(m.member)
                            .await?
                            .map(|l| self.browser_link(&l.url))
                            .transpose()?
                    } else {
                        None
                    };
                    members.push(json!({"id":m.member, "link":is_link, "machine":m.kind == MemberKind::Machine, "server":m.kind == MemberKind::Server,
                        "role":m.role, "saved":saved, "inherited":m.inherited,
                        "me":m.member.0 == account_id.0,"safety":m.safety_number}));
                }
                for i in target.invites().await? {
                    if i.status == "pending" || i.status == "accepted" {
                        invites.push(
                            json!({"id":i.invite_id,"username":local_name(&i.email),"role":i.role,
                            "status":i.status,"canComplete":i.completable_here,"withHistory":i.with_history}),
                        );
                    }
                }
                return Ok(json!({"members":members,"invites":invites}));
            }
            RemoveLink { space, member } => self.space(space).await?.remove_link(member).await?,
            RemoveMember { space, account } => {
                self.space(space).await?.remove_member(account).await?
            }
            SetRole {
                space,
                account,
                role,
            } => {
                validate_role(role)?;
                self.space(space).await?.set_role(account, role).await?;
            }
            Invite {
                space,
                node,
                username,
                role,
                with_history,
            } => {
                validate_role(role)?;
                let to_email = if username.contains('@') {
                    // A provider's verified address can be invited directly.
                    // The user still checks the account ID before granting keys.
                    if username.len() > 254
                        || username
                            .chars()
                            .any(|c| c.is_control() || c.is_whitespace())
                        || !username.split_once('@').is_some_and(|(local, domain)| {
                            !local.is_empty() && !domain.is_empty() && !domain.contains('@')
                        })
                    {
                        return Err(Error::InvalidArgument(
                            "Enter a username or verified email address.".into(),
                        ));
                    }
                    username.clone()
                } else if (3..=40).contains(&username.len())
                    && username.as_bytes()[0].is_ascii_alphanumeric()
                    && username.bytes().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-')
                    })
                {
                    format!("{username}@drive.invalid")
                } else {
                    return Err(Error::InvalidArgument(
                        "Enter a username or verified email address.".into(),
                    ));
                };
                let me = sync.me().await?;
                if me.email.eq_ignore_ascii_case(&to_email) {
                    return Err(Error::InvalidArgument(
                        "Choose someone else's account.".into(),
                    ));
                }
                let inv = self
                    .node(space, node)
                    .await?
                    .share(ShareOptions {
                        to_email,
                        role,
                        with_history,
                        delivery: Delivery::SelfDelivered,
                        expires_in_ms: None,
                    })
                    .await?;
                return Ok(
                    json!({"url":self.browser_link(&inv.link)?, "space":inv.space_id,
                        "id":inv.invite_id, "withHistory":with_history, "role":role, "username":username}),
                );
            }
            InviteLink { space, invite } => {
                let url = self
                    .space(space)
                    .await?
                    .invite_link(invite)
                    .await?
                    .ok_or_else(|| {
                        Error::InvalidArgument(
                            "Use the browser that created the invitation.".into(),
                        )
                    })?;
                return Ok(json!(self.browser_link(&url)?));
            }
            Invitations => {
                let mut list = vec![];
                for i in sync.invitations().await? {
                    if i.namespace == NAMESPACE {
                        list.push(json!({"id":i.invite_id,"from":local_name(&i.inviter_email),
                            "role":i.role,"space":i.space_id,"status":i.status}));
                    }
                }
                return Ok(json!(list));
            }
            Inspect { url } => {
                let public = sync.inspect_invite(&self.invite_url(&url)?).await?;
                if public.namespace != NAMESPACE {
                    return Err(Error::InvalidArgument(
                        "This is not a Drive invitation.".into(),
                    ));
                }
                return Ok(
                    json!({"id":public.invite_id,"from":local_name(&public.inviter_email),
                    "role":public.role,"status":public.status}),
                );
            }
            Accept { url } => {
                let id = match sync.accept_invite(&self.invite_url(&url)?, None).await {
                    // The invitation exists, but isn't listed for this account
                    // or its verified email.
                    Err(
                        Error::NotFound
                        | Error::Server {
                            code: fsync_client::ProtoErrorCode::InviteEmailMismatch,
                            ..
                        },
                    ) => {
                        return Err(Error::InvalidArgument(
                            "This invitation is for a different account.".into(),
                        ));
                    }
                    result => result?,
                };
                return Ok(json!(id));
            }
            Recipient { space, invite } => {
                let account = self.space(space).await?.invite_recipient(invite).await?;
                return Ok(
                    json!({"account":account, "safety":safety_number(&account_id, &account)}),
                );
            }
            Complete {
                space,
                invite,
                account,
            } => {
                self.space(space)
                    .await?
                    .complete_invite_for(invite, account)
                    .await?
            }
            CancelInvite { space, invite } => {
                self.space(space).await?.cancel_invite(invite).await?
            }
            _ => return Err(Error::InvalidArgument("Unknown sharing command.".into())),
        }
        Ok(Value::Null)
    }
}
