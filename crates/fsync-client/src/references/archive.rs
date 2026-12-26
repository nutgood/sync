//! Verification of former collection writers after an audience is deleted.
//! These entries go into the library journal cache only. They must never
//! become a live space, feed membership, or a source for decryption keys.
use super::*;
use fsync_proto::keyring::state::{AtMinChainLen, KeyringState};

impl Library {
    pub(super) async fn archived_membership(
        &self,
        space: SpaceId,
        local: bool,
    ) -> Result<KeyringState, Error> {
        let mut state: Option<KeyringState> = None;
        let mut last = None;
        let prefix = self.local(b'h')?;
        loop {
            let start = state.as_ref().map_or(0, |v| v.len());
            let key = [prefix.as_slice(), &space.0, &start.to_be_bytes()].concat();
            let stored = self
                .inner
                .db
                .get_rec::<EvidencePage>(table::META, &key)
                .await?;
            let (page, save) = match stored {
                Some(page) => (page, false),
                None if local => return Err(Error::KeyUnavailable),
                None => {
                    let request = Archive {
                        library: self.scope.library,
                        space,
                        start,
                    };
                    (self.request("archive", &request).await?, true)
                }
            };
            if page.entries.is_empty()
                || page.entries.len() > 128
                || page.last.space != space
                || last.get_or_insert_with(|| page.last.clone()) != &page.last
                || page.entries.len() > page.last.length.saturating_sub(start) as usize
            {
                return Err(invalid());
            }
            for raw in &page.entries {
                let req = match &state {
                    None => KeyringState::genesis_signer_requirement(&raw.0),
                    Some(v) => v.signer_requirement(&raw.0),
                }
                .map_err(|_| invalid())?;
                let chain = crate::account::chain::load_chain(&self.inner, &req.account).await?;
                if chain.is_none_or(|c| c.len() < req.min_chain_len) {
                    if local {
                        return Err(Error::KeyUnavailable);
                    }
                    self.chain(req.account, req.min_chain_len).await?;
                }
                let lookup = AtMinChainLen(|a: &AccountId| self.inner.chain(a));
                match &mut state {
                    None => {
                        let (v, _) =
                            KeyringState::genesis(&raw.0, &lookup).map_err(|_| invalid())?;
                        if v.space_id() != space
                            || v.owner() != self.scope.owner
                            || v.namespace() != self.inner.config.namespace
                            || v.confidentiality() != self.scope.confidentiality
                        {
                            return Err(invalid());
                        }
                        state = Some(v);
                    }
                    Some(v) => {
                        v.apply(&raw.0, &lookup).map_err(|_| invalid())?;
                    }
                }
            }
            let view = state.as_ref().ok_or_else(invalid)?;
            let end = page.last.length == view.len();
            if end
                && (view.pending_epoch()
                    || Epoch::at(view, view.len()).as_ref() != Some(&page.last))
            {
                return Err(invalid());
            }
            if save {
                let mut batch = WriteBatch::default();
                store::put_rec(&mut batch, table::META, key, &page);
                self.inner.db.commit(batch).await?;
            }
            if end {
                return state.ok_or_else(invalid);
            }
        }
    }
}
