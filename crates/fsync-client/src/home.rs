//! Stable, application-scoped home selection across clients and policy changes.
//! All identifiers returned by the server are hints until the signed root and
//! membership have been verified by the ordinary sync engine.

use crate::{
    Confidentiality, Error, HomeRoot, HomeSettings, Space, Sync, host::WriteBatch, store::table,
};
use fsync_proto::ids::SpaceId;

impl Sync {
    /// Look up the current identity's sign-in options without creating an account or device.
    /// A legacy server returns `None` and uses the ordinary encrypted enrollment flow.
    pub async fn sign_in_options(&self) -> Result<Option<crate::SignInOptions>, Error> {
        if self.inner.api.instance()?.spaces.is_none() {
            return Ok(None);
        }
        let options = self
            .inner
            .api
            .sign_in_options(&self.inner.config.namespace)
            .await?;
        if !options.policy.valid() || (!options.registered && options.existing_home.is_some()) {
            return Err(Error::Protocol("invalid sign-in options".into()));
        }
        Ok(Some(options))
    }

    /// Select the sign-in flow without registering an inaccessible extra device.
    /// Existing encrypted homes require primary approval even after a default change.
    pub async fn offer_plaintext_sign_in(&self) -> Result<bool, Error> {
        if !self.space_policy()?.plaintext_login {
            return Ok(false);
        }
        let Some(options) = self.sign_in_options().await? else {
            return Ok(false);
        };
        Ok(options.policy.plaintext_login
            && options.existing_home.unwrap_or(options.policy.home) == Confidentiality::Plaintext)
    }

    /// Settings for this account and application namespace. The optional home
    /// is advisory. Use [`Sync::home`] to return a verified handle.
    pub async fn home_settings(&self) -> Result<HomeSettings, Error> {
        self.inner.ready_identity()?;
        if self.inner.api.instance()?.spaces.is_none() {
            return Ok(HomeSettings {
                policy: Default::default(),
                home: None,
                existing: false,
            });
        }
        let info = self
            .inner
            .api
            .home_settings(&self.inner.config.namespace)
            .await?;
        if !info.policy.valid() || info.home.is_some() && !info.existing {
            return Err(Error::Protocol("inconsistent home assignment".into()));
        }
        Ok(info)
    }

    fn home_key(&self) -> Result<Vec<u8>, Error> {
        let owner = self.inner.ready_identity()?.account_id();
        Ok([
            b"app-home/1/".as_slice(),
            owner.as_bytes(),
            self.inner.config.namespace.as_bytes(),
        ]
        .concat())
    }

    fn check_home(
        &self,
        space: &Space,
        expected: Option<Confidentiality>,
    ) -> Result<HomeRoot, Error> {
        let cell = space.cell()?;
        cell.check_not_faulted()?;
        cell.check_engine()?;
        let view = cell.view().ok_or(Error::KeyUnavailable)?;
        let mode = view.state.confidentiality();
        if view.state.parent().is_some()
            || view.state.namespace() != self.inner.config.namespace
            || view.state.owner() != self.inner.ready_identity()?.account_id()
            || expected.is_some_and(|m| m != mode)
        {
            return Err(Error::Protocol(
                "home assignment does not match its signed root".into(),
            ));
        }
        if self.plaintext_only() && mode == Confidentiality::E2ee {
            return Err(Error::KeyUnavailable);
        }
        let member = view
            .local_member(&self.inner, &crate::MemberId::from(view.state.owner()))
            .ok_or(Error::KeyUnavailable)?;
        if !member.role.can_write() {
            return Err(Error::InvalidArgument(
                "This drive is read-only on this device. Open it on a device with write access or use account recovery.".into(),
            ));
        }
        Ok(HomeRoot {
            space_id: space.id(),
            confidentiality: mode,
        })
    }

    async fn remember_home(&self, space: Space, root: HomeRoot) -> Result<Space, Error> {
        if self.check_home(&space, Some(root.confidentiality))? != root {
            return Err(Error::Protocol("server returned a different home".into()));
        }
        let mut b = WriteBatch::default();
        b.put(table::META, self.home_key()?, root.space_id.0.to_vec());
        self.inner.db.commit(b).await?;
        Ok(space)
    }

    async fn bound_home(&self, root: HomeRoot) -> Result<Space, Error> {
        if self.plaintext_only() && root.confidentiality == Confidentiality::E2ee {
            return Err(Error::KeyUnavailable);
        }
        let space = self.space_by_id(root.space_id).await?;
        let cell = space.cell()?;
        crate::sync_loop::catch_up(&self.inner, &cell).await?;
        self.remember_home(space, root).await
    }

    /// Open the verified home of this account in the configured namespace.
    /// `new_profile` is only applied at initial creation. A changed default
    /// never replaces an existing root. Before enabling readable homes, show
    /// users who can see their content. Offline startup uses the local binding.
    /// A home requires write access. A device with read-only recovery
    /// access can still open the space by ID.
    pub async fn home(&self, name: &str, new_profile: Confidentiality) -> Result<Space, Error> {
        let inner = &self.inner;
        let cache = self.home_key()?;
        if let Some(bytes) = inner.db.get(table::META, &cache).await?
            && let Some(id) = SpaceId::from_bytes(&bytes)
            && inner
                .space_cell(&id)
                .is_some_and(|cell| cell.rec().followed && cell.view().is_some())
        {
            let space = self.handle(id);
            self.check_home(&space, None)?;
            return Ok(space);
        }
        if inner.api.instance()?.spaces.is_none() {
            return self.space_with_confidentiality(name, new_profile).await;
        }
        let _lookup = inner.lookup_lock.lock().await;
        crate::resume_creates(inner, Some(name)).await?;
        let info = self.home_settings().await?;
        let mode = info.home.map_or(new_profile, |root| root.confidentiality);
        if info.policy.plaintext_login
            && mode == Confidentiality::Plaintext
            && !inner.plaintext_only()
        {
            self.request_plaintext_access().await?;
        }
        if let Some(root) = info.home {
            return self.bound_home(root).await;
        }
        if info.existing {
            let space = self
                .find_named_space(name, None)
                .await?
                .ok_or(Error::KeyUnavailable)?;
            let root = self.check_home(&space, None)?;
            let confirmed = inner.api.adopt_home(&inner.config.namespace, root).await?;
            return self.remember_home(space, confirmed).await;
        }
        match self.create_root(name, new_profile, true).await {
            Ok(space) => {
                let root = self.check_home(&space, Some(new_profile))?;
                self.remember_home(space, root).await
            }
            Err(e @ Error::Server { .. }) if !e.outcome_unknown() => {
                // Two devices can both see a new account. The loser follows
                // the committed winner and never publishes a second drive.
                match self.home_settings().await?.home {
                    Some(root) => self.bound_home(root).await,
                    None => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }
}
