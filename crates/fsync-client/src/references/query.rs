//! Validate paginated secondary-index answers against the signed journal
//! or a covered subscription. A count is never a completeness proof.
use super::*;
use std::sync::OnceLock;

// Sort exactly like the server's collection index. Include the link ID
// so a duplicate in a malformed journal cannot silently replace a result.
type Entry = (RefId, u64, RefId, RefId, u64, RefId);

fn entry(k: &LinkKey) -> Entry {
    (
        k.collection.id,
        k.collection.incarnation,
        k.policy,
        k.object.id,
        k.object.incarnation,
        k.id,
    )
}

// Most applications already have a SQL index. Only pay for this one if
// querying the server. After first use, maintain it across incremental
// updates and share unchanged branches across snapshots.
#[derive(Clone, Default)]
pub(super) struct LinkIndex(OnceLock<imbl::OrdSet<Entry>>);

impl LinkIndex {
    pub(super) fn add(&mut self, key: &LinkKey) {
        if let Some(set) = self.0.get_mut() {
            set.insert(entry(key));
        }
    }

    pub(super) fn remove(&mut self, key: &LinkKey) {
        if let Some(set) = self.0.get_mut() {
            set.remove(&entry(key));
        }
    }

    fn ids<'a>(
        &'a self,
        c: &Endpoint,
        policy: RefId,
        keys: impl Iterator<Item = &'a LinkKey>,
    ) -> impl Iterator<Item = RefId> + 'a {
        let set = self.0.get_or_init(|| keys.map(entry).collect());
        let a = RefId([0; 16]);
        let z = RefId([255; 16]);
        set.range(
            (c.id, c.incarnation, policy, a, 0, a)..=(c.id, c.incarnation, policy, z, u64::MAX, z),
        )
        .map(|e| e.5)
    }
}

/// Select live links in one relation and collection lifetime. A new commit
/// affecting selection requires a refresh and retry of the whole query.
#[must_use]
pub struct LinkQuery<'a> {
    library: &'a Library,
    reader: Option<&'a Subscription>,
    collection: Endpoint,
    policy: RefId,
    predicate: Option<Predicate>,
    limit: u16,
}

impl Library {
    /// Check a collection index against the owner's journal after refresh.
    pub fn links_in(&self, collection: &Endpoint, policy: RefId) -> LinkQuery<'_> {
        LinkQuery {
            library: self,
            reader: None,
            collection: collection.clone(),
            policy,
            predicate: None,
            limit: QUERY_ROWS as u16,
        }
    }
}

impl Subscription {
    /// Check a collection index against a complete, checkpointed audience
    /// explicitly requested when subscribing. Partial feeds cannot count.
    pub fn links_in<'a>(
        &'a self,
        library: &'a Library,
        collection: &Endpoint,
        policy: RefId,
    ) -> LinkQuery<'a> {
        LinkQuery {
            reader: Some(self),
            ..library.links_in(collection, policy)
        }
    }
}

impl LinkQuery<'_> {
    /// Bound candidate rows per request. The default is the protocol
    /// maximum. Smaller budgets can help very constrained clients.
    pub fn page_size(mut self, limit: u16) -> Self {
        self.limit = limit.clamp(1, QUERY_ROWS as u16);
        self
    }

    /// Disclose a filter to the server. Only the operators and values in
    /// the signed declaration are permitted. Missing fields do not match.
    pub fn matching(mut self, predicate: Predicate) -> Self {
        self.predicate = Some(predicate);
        self
    }

    /// List verified associations in stable object order.
    pub async fn list(&self) -> Result<Vec<LinkKey>, Error> {
        Ok(self.run(false).await?.1)
    }

    /// Count verified associations without transferring their IDs.
    pub async fn count(&self) -> Result<usize, Error> {
        Ok(self.run(true).await?.0)
    }

    async fn run(&self, count_only: bool) -> Result<(usize, Vec<LinkKey>), Error> {
        let lib = self.library;
        lib.supported(self.reader.is_some())?;
        if lib.inner.api.instance()?.limits.shared_ref_query != Some(VERSION) {
            return Err(Error::UnsupportedEngine);
        }
        let mut expected = 0usize;
        let mut keys = Vec::new();
        let mut include = |key: &LinkKey, public: &[Value]| {
            if self.predicate.as_ref().is_none_or(|f| f.matches(public)) {
                expected += 1;
                if !count_only {
                    keys.push(key.clone());
                }
            }
        };
        let c = &self.collection;
        let policy = self.policy;
        let (cut, declaration) = if let Some(sub) = self.reader {
            let catalog = sub.query_catalog(lib, c).await?;
            let mut consent = None;
            for id in catalog
                .index
                .ids(c, policy, catalog.links.values().map(|l| &l.key))
            {
                let link = catalog.links.get(&id).ok_or_else(invalid)?;
                let p = link.declaration();
                if p.id != policy || consent.replace(p).is_some_and(|old| old != p) {
                    return Err(invalid());
                }
                include(&link.key, &link.public);
            }
            (sub.progress().cut, consent)
        } else {
            lib.graph.audience(c)?;
            let p = lib.policy(policy).ok_or(Error::NotFound)?;
            for id in lib
                .graph
                .index
                .ids(c, policy, lib.graph.links.values().map(|(_, l)| &l.key))
            {
                let (_, link) = lib.graph.links.get(&id).ok_or_else(invalid)?;
                // Logical deletion precedes physical cleanup of the index.
                if lib.graph.revision(&link.key.object).is_ok() {
                    include(&link.key, &link.attributes.public);
                }
            }
            (lib.position(), Some(p))
        };
        if let Some(f) = &self.predicate
            && declaration.is_none_or(|p| !f.allowed(p))
        {
            return Err(Error::InvalidArgument(
                "filter outside the verified declaration".into(),
            ));
        }
        let mut q = SelectLinks {
            minimum: VERSION,
            library: lib.scope.library,
            collection: c.clone(),
            policy,
            cut,
            predicate: self.predicate.clone(),
            count_only,
            limit: self.limit,
            cursor: None,
        };
        let mut seen = BTreeSet::new();
        let mut total = 0usize;
        // Every physical candidate requires at least one journal entry.
        // Even an empty page must make progress through this fixed cut.
        for _ in 0..cut.div_ceil(u64::from(self.limit)).max(1) {
            let page: LinkPage = lib.request("query", &q).await?;
            if self.reader.is_some_and(|sub| sub.catalog().is_none()) {
                return Err(changed());
            }
            let n = usize::from(page.matched);
            let end = total.checked_add(n).ok_or_else(invalid)?;
            if page.cut != cut
                || n > usize::from(self.limit)
                || end > expected
                || if count_only {
                    !page.links.is_empty()
                } else {
                    !page
                        .links
                        .iter()
                        .copied()
                        .eq(keys[total..end].iter().map(|k| k.id))
                }
            {
                return Err(invalid());
            }
            total = end;
            let Some(next) = page.next else {
                return if total == expected {
                    Ok((total, keys))
                } else {
                    Err(invalid())
                };
            };
            if next.0.is_empty() || next.0.len() > 256 || !seen.insert(next.0.clone()) {
                return Err(invalid());
            }
            q.cursor = Some(next);
        }
        Err(invalid())
    }
}
