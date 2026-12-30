//! Optional discovery of schemas for tools which let users review DDL.
//! Applications shipping their own schema can ignore this API entirely.

use crate::{Database, Error, Result, Schema};
use fsync_client::{Space, StreamPin, streams::StreamReader};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const CATALOG: &str = "org.fsync.sqlite.catalog";

/// An advertised schema. Treat it as inert, untrusted data until it matches
/// the application's own definition or a user has reviewed the SQL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Descriptor {
    /// Name local to the space.
    pub name: String,
    /// DDL and merge rules intentionally shared with space members.
    pub schema: Schema,
}

impl Database {
    /// Keep this version and the space's schema catalogue available on
    /// this device, across checkpoint pruning, restarts and cache eviction.
    /// This does not publish the schema or grant access to anyone. Removing
    /// the selection never deletes local writes or modifies remote data.
    pub async fn pin(&self, offline: bool) -> Result<Option<StreamPin>> {
        if !offline {
            return Ok(self.log.pin(false).await?);
        }
        let schemas = self.log.space().stream(CATALOG, 1)?;
        Ok(Some(self.log.pin_with(&[schemas]).await?))
    }

    /// Local offline state, counting this version and the catalogue.
    pub fn pin_status(&self) -> Option<StreamPin> {
        self.log.pin_status()
    }

    /// Publish a copy of this schema inside an encrypted catalogue. Explicitly
    /// opt in only for applications that want interactive schema discovery.
    /// A database that has no data and was never listed must also pass
    /// [Schema::inspect]. An existing one can always be listed again.
    pub async fn publish_schema(&self) -> Result<()> {
        let space = self.log.space();
        let desc = Descriptor {
            name: self.name.clone(),
            schema: self.layout.schema.clone(),
        };
        let reader = space.stream(CATALOG, 1)?.reader().await?;
        if reader.history_generation() != self.current {
            return Err(Error::NewMembers);
        }
        let entries = catalogue(space, &reader, reader.history_floor()).await?;
        let mut collision = false;
        for entry in entries {
            if entry.name == self.name && entry.schema.version == desc.schema.version {
                if entry.schema.fingerprint() == self.layout.hash {
                    return Ok(());
                }
                collision = true;
            }
        }
        if collision {
            return Err(Error::SchemaMismatch);
        }
        if self.model.seen.is_empty()
            && self.blocked.is_empty()
            && !catalogue(space, &reader, 0)
                .await?
                .iter()
                .any(|d| d.name == self.name && d.schema.fingerprint() == self.layout.hash)
        {
            self.schema().inspect()?;
        }
        let bytes = serde_json::to_vec(&desc).map_err(|_| Error::InvalidChange)?;
        reader.guarded().append(&bytes).await?;
        Ok(())
    }

    /// Is this schema discoverable by people without past history?
    pub async fn listed(&self) -> Result<bool> {
        Ok(Self::current_catalogue(self.log.space())
            .await?
            .iter()
            .any(|d| d.name == self.name && d.schema.fingerprint() == self.layout.hash))
    }

    /// Discover advertised schemas. Never executes SQL or opens a database.
    /// Different proposals for one name and generation remain distinguishable.
    pub async fn catalogue(space: &Space) -> Result<Vec<Descriptor>> {
        let reader = space.stream(CATALOG, 1)?.reader().await?;
        catalogue(space, &reader, 0).await
    }

    /// Descriptors visible to members who joined without prior history.
    pub async fn current_catalogue(space: &Space) -> Result<Vec<Descriptor>> {
        let reader = space.stream(CATALOG, 1)?.reader().await?;
        catalogue(space, &reader, reader.history_floor()).await
    }
}

async fn catalogue(
    space: &Space,
    reader: &StreamReader,
    mut after: u64,
) -> Result<Vec<Descriptor>> {
    let mut entries = BTreeMap::new();
    loop {
        let page = reader.read(after, 16).await?;
        if page.is_empty() {
            break;
        }
        for e in page {
            after = e.seq;
            if e.through != 0 {
                continue;
            }
            let Ok(d) = serde_json::from_slice::<Descriptor>(&e.data) else {
                continue;
            };
            if d.name.trim().is_empty()
                || d.schema.version == 0
                || d.schema.ddl.len() > 256 * 1024
                || d.schema.rules.len() > 4096
                || space
                    .stream(&format!("org.fsync.sqlite/{}", d.name), d.schema.version)
                    .is_err()
            {
                continue;
            }
            let key = (d.name.clone(), d.schema.version, d.schema.fingerprint());
            entries.entry(key).or_insert(d);
        }
    }
    Ok(entries.into_values().collect())
}
