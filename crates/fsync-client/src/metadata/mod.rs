//! Optional per-space typed metadata (Draft 0.3 §13.2). The application
//! supplies its definition on each device, just as it does for a view.
//! This layer validates ordinary metadata without changing the raw API.
//!
//! ```no_run
//! # use fsync_client::{Error, Space, Node, MetaValue, metadata::*};
//! # async fn example(space: &Space, track: &Node) -> Result<(), Error> {
//! let catalogue = space.define_metadata(
//!     MetaSchema::new("tracks", 1)
//!         .required("artist", MetaType::Text)
//!         .optional("rating", MetaType::Int),
//! )?;
//! let typed = track.typed_meta(&catalogue)?;
//! typed.patch([
//!     ("artist", Some(MetaValue::Text("Nora Vale".into()))),
//!     ("rating", Some(MetaValue::Int(5))),
//! ]).await?;
//! let fields = typed.read().await?;
//! # Ok(()) }
//! ```

mod schema;
#[cfg(test)]
mod tests;

pub use schema::{Diagnostic, Field, MetaSchema, MetaType};

use std::collections::BTreeMap;
use std::rc::Rc;

use fsync_crypto::hash::hash;
use fsync_tree::{FK_WRAP_LEN, HeadKind, MAX_RECORD, MetaOp, NodeRecord};

use crate::log::build::plain_meta;
use crate::objects::{self, Stage};
use crate::{Error, MetaValue, Node, NodeId, PutOptions, PutSource, Space};

type Raw = BTreeMap<String, Vec<u8>>;
type Changes = BTreeMap<String, Option<Vec<u8>>>;

/// The written revision of a named schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Revision {
    /// Application-defined version.
    pub version: u32,
    /// The fingerprint of the declarations, as returned by [MetaSchema::code_hash].
    pub code_hash: [u8; 32],
}

impl Revision {
    fn of(schema: &MetaSchema) -> Self {
        Self {
            version: schema.version(),
            code_hash: schema.code_hash(),
        }
    }

    fn mismatch(self, found: Self) -> Option<Diagnostic> {
        if self.version != found.version {
            Some(Diagnostic::Version {
                expected: self.version,
                found: found.version,
            })
        } else if self.code_hash != found.code_hash {
            Some(Diagnostic::Conflict(self.version))
        } else {
            None
        }
    }
}

/// A read that distinguishes missing, invalid and incompatible values.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Highest written revision, absent on an unstamped raw record.
    pub written: Option<Revision>,
    /// Individually well-typed declared fields, even when other fields fail.
    pub fields: BTreeMap<String, MetaValue>,
    /// All schema issues, then the first problem on each declared field.
    pub diagnostics: Vec<Diagnostic>,
}

impl Report {
    /// Whether strict reading of this record would succeed.
    pub fn is_valid(&self) -> bool {
        self.diagnostics.is_empty()
    }

    fn strict(self) -> Result<BTreeMap<String, MetaValue>, Error> {
        if let Some(problem) = self.diagnostics.into_iter().next() {
            return Err(problem.invalid());
        }
        Ok(self.fields)
    }
}

/// A definition bound to one local space. Hold this handle for as long
/// as the application uses the definition. It is cheap to clone.
#[derive(Clone, Debug)]
pub struct Metadata {
    space: Space,
    schema: Rc<MetaSchema>,
    prefix: String,
    revision: Revision,
}

/// A typed projection of a single stable node ID.
#[derive(Clone, Debug)]
pub struct TypedMeta {
    binding: Metadata,
    node: Node,
}

impl Space {
    /// Validate and bind an application definition. Registration is local
    /// and performs no writes. Multiple revisions may coexist for migration.
    pub fn define_metadata(&self, schema: MetaSchema) -> Result<Metadata, Error> {
        self.cell()?.check_not_faulted()?;
        schema.check()?;
        let key = hash(
            fsync_crypto::ctx::METADATA_SCHEMA_NAME,
            &[schema.name().as_bytes()],
        );
        Ok(Metadata {
            space: self.clone(),
            prefix: format!("fsync.schema.v1.{}.", hex::encode(key)),
            revision: Revision::of(&schema),
            schema: Rc::new(schema),
        })
    }
}

impl Node {
    /// Select a definition bound to this node's device and space. Resolve
    /// a mounted node against its own space before selecting the schema.
    pub fn typed_meta(&self, metadata: &Metadata) -> Result<TypedMeta, Error> {
        if metadata.space.id != self.space.id
            || !Rc::ptr_eq(&metadata.space.inner, &self.space.inner)
        {
            return Err(Error::InvalidArgument(
                "The schema belongs to a different device or space.".into(),
            ));
        }
        Ok(TypedMeta {
            binding: metadata.clone(),
            node: self.clone(),
        })
    }
}

impl Metadata {
    /// The definition supplied at binding time.
    pub fn definition(&self) -> &MetaSchema {
        &self.schema
    }

    /// The schema identity stored by typed writes.
    pub fn revision(&self) -> Revision {
        self.revision
    }

    /// Validate a complete set of fields offline. Undeclared and duplicate
    /// fields are rejected. Raw fields owned by other applications on a
    /// stored node do not participate in this validation.
    pub fn validate(&self, fields: &[(String, MetaValue)]) -> Result<(), Error> {
        self.complete(fields.iter().cloned()).map(|_| ())
    }

    /// Create or replace a file in this space and set its declared fields in
    /// the same durable batch. Supply every required field in `options.meta`.
    /// Omitted optional fields keep their values on replacement. This method
    /// never follows a mount into a space with a different schema.
    pub async fn put(
        &self,
        path: &str,
        data: PutSource,
        mut options: PutOptions,
    ) -> Result<Node, Error> {
        let changes = self.complete(std::mem::take(&mut options.meta))?;
        let cell = self.space.check_writable()?;
        let data = objects::prechunk(
            &self.space.inner,
            &cell,
            data,
            &options,
            objects::Destination::Path(path),
            None,
        )
        .await?;
        let id = self
            .space
            .staged(format!("put {path}"), async |inner, cell, stage| {
                let node = stage.put(inner, cell, path, data, options).await?;
                self.write(stage, node, changes, None).await?;
                Ok(node)
            })
            .await?;
        Ok(self.space.node_handle(id))
    }

    fn complete(
        &self,
        input: impl IntoIterator<Item = (String, MetaValue)>,
    ) -> Result<Changes, Error> {
        let changes = self.edits(input.into_iter().map(|(k, v)| (k, Some(v))), None)?;
        for (name, field) in self.schema.fields() {
            if field.required && !changes.contains_key(name) {
                return Err(Diagnostic::Missing(name.clone()).invalid());
            }
        }
        Ok(changes)
    }

    fn edits(
        &self,
        input: impl IntoIterator<Item = (impl Into<String>, Option<MetaValue>)>,
        from: Option<&MetaSchema>,
    ) -> Result<Changes, Error> {
        let mut changes = Changes::new();
        let mut size = self.key(self.revision.version).len() + self.revision.code_hash.len();
        for (name, value) in input {
            let name = name.into();
            let bytes = match value {
                Some(value) => Some(self.schema.encode(&name, value)?),
                None if self.schema.fields().contains_key(&name)
                    || from.is_some_and(|old| old.fields().contains_key(&name)) =>
                {
                    None
                }
                None => return Err(schema::unknown(&name)),
            };
            if let Some(bytes) = &bytes {
                size += name.len() + bytes.len();
                if size > MAX_RECORD {
                    return Err(too_large());
                }
            }
            if changes.insert(name.clone(), bytes).is_some() {
                return Err(Error::InvalidArgument(format!(
                    "Field {name} was supplied twice."
                )));
            }
        }
        Ok(changes)
    }

    // The version belongs in the key. A late offline edit under an old
    // revision cannot erase the evidence of a newer revision. The next
    // validated write under the highest revision resolves mixed markers.
    fn revisions(&self, raw: &Raw) -> Result<Vec<Revision>, Diagnostic> {
        let mut revisions = Vec::new();
        for (key, value) in raw {
            let Some(suffix) = key.strip_prefix(&self.prefix) else {
                continue;
            };
            if suffix.len() != 8
                || !suffix
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Err(Diagnostic::InvalidMarker);
            }
            let version = u32::from_str_radix(suffix, 16).map_err(|_| Diagnostic::InvalidMarker)?;
            let Some(MetaValue::Bytes(hash)) = MetaValue::decode_bytes(value) else {
                return Err(Diagnostic::InvalidMarker);
            };
            if version == 0 {
                return Err(Diagnostic::InvalidMarker);
            }
            revisions.push(Revision {
                version,
                code_hash: hash.try_into().map_err(|_| Diagnostic::InvalidMarker)?,
            });
        }
        Ok(revisions)
    }

    fn inspect(&self, raw: &Raw) -> Report {
        let mut report = Report::default();
        match self.revisions(raw) {
            Ok(revisions) => {
                report.written = revisions.last().copied();
                if let Some(issue) = report.written.and_then(|r| self.revision.mismatch(r)) {
                    report.diagnostics.push(issue);
                }
                if revisions.len() > 1 {
                    report.diagnostics.push(Diagnostic::MixedVersions);
                }
            }
            Err(problem) => report.diagnostics.push(problem),
        }
        for (name, field) in self.schema.fields() {
            let Some(bytes) = raw.get(name) else {
                if field.required {
                    report.diagnostics.push(Diagnostic::Missing(name.clone()));
                }
                continue;
            };
            let Some(value) = MetaValue::decode_bytes(bytes) else {
                report
                    .diagnostics
                    .push(Diagnostic::InvalidEncoding(name.clone()));
                continue;
            };
            if let Some(issue) = field.kind.mismatch(&value, &mut name.clone()) {
                report.diagnostics.push(issue);
            } else {
                report.fields.insert(name.clone(), value);
            }
        }
        report
    }

    // Build exactly one metadata op against the same provisional record
    // we validated. Space::staged holds the mutex until durable enqueue.
    async fn write(
        &self,
        stage: &mut Stage,
        node: NodeId,
        mut changes: Changes,
        from: Option<Revision>,
    ) -> Result<(), Error> {
        let mut record = stage.record(node).await?.ok_or(Error::NotFound)?;
        // A file update can already exceed the record limit before the
        // requested metadata removals. Do not commit a metadata-only put.
        if let Some((_, version)) = stage.versions.last()
            && version.node_id == node
            && !record
                .heads
                .iter()
                .any(|head| head.version_id == version.version_id.0)
        {
            return Err(Error::InvalidArgument(
                "The file version could not be staged.".into(),
            ));
        }
        let current = self.revisions(&record.meta).map_err(Diagnostic::invalid)?;
        if let Some(&written) = current.last() {
            if let Some(issue) = from.unwrap_or(self.revision).mismatch(written) {
                return Err(issue.invalid());
            }
        } else if from.is_some() {
            return Err(Error::InvalidArgument(
                "The node has no previous schema marker.".into(),
            ));
        }
        for previous in current {
            if previous.version < self.revision.version {
                changes.insert(self.key(previous.version), None);
            }
        }
        changes.insert(
            self.key(self.revision.version),
            Some(MetaValue::Bytes(self.revision.code_hash.to_vec()).to_bytes()),
        );
        for (key, change) in &changes {
            if let Some(bytes) = change {
                record.meta.insert(key.clone(), bytes.clone());
            } else {
                record.meta.remove(key);
            }
        }
        self.inspect(&record.meta).strict()?;
        check_record_size(record)?;
        stage.push(plain_meta(&MetaOp { node, set: changes })).await
    }

    fn key(&self, version: u32) -> String {
        format!("{}{:08x}", self.prefix, version)
    }
}

// A provisional file version gains an FK wrap at signing. Reserve the
// space before staging, so an oversized metadata op cannot silently vanish.
fn check_record_size(mut record: NodeRecord) -> Result<(), Error> {
    for head in &mut record.heads {
        if head.kind == HeadKind::Version && head.fk.is_none() {
            head.fk_epoch = Some(u32::MAX);
            head.fk = Some(vec![0; FK_WRAP_LEN]);
            head.pos.seq = u64::MAX;
        }
    }
    if record.encode().len() > MAX_RECORD {
        return Err(too_large());
    }
    Ok(())
}

fn too_large() -> Error {
    Error::InvalidArgument("Metadata exceeds the node record limit.".into())
}

impl TypedMeta {
    /// Inspect all declared fields, even on a raw or incompatible node.
    pub async fn inspect(&self) -> Result<Report, Error> {
        Ok(self.binding.inspect(&self.node.record().await?.meta))
    }

    /// Read all declared fields, rejecting an invalid record.
    pub async fn read(&self) -> Result<BTreeMap<String, MetaValue>, Error> {
        self.inspect().await?.strict()
    }

    /// Read a declared field after validating the entire record. A missing
    /// optional field yields `None`. An absent required field is an error.
    pub async fn get(&self, name: &str) -> Result<Option<MetaValue>, Error> {
        if !self.binding.schema.fields().contains_key(name) {
            return Err(schema::unknown(name));
        }
        Ok(self.read().await?.remove(name))
    }

    /// Set one field. Use [Self::patch] to supply several required fields together.
    pub async fn set(&self, field: &str, value: MetaValue) -> Result<(), Error> {
        self.patch([(field, Some(value))]).await
    }

    /// Remove an optional field.
    pub async fn remove(&self, field: &str) -> Result<(), Error> {
        self.patch([(field, None)]).await
    }

    /// Apply sets and removals atomically. A patch must leave every declared
    /// field valid. An empty patch can adopt an unstamped raw record or
    /// reconcile markers after simultaneous updates from different revisions.
    pub async fn patch(
        &self,
        changes: impl IntoIterator<Item = (impl Into<String>, Option<MetaValue>)>,
    ) -> Result<(), Error> {
        self.apply(self.binding.edits(changes, None)?, None).await
    }

    /// Explicitly migrate from a known earlier definition of the same
    /// schema. The exact source revision is checked at commit time.
    /// Old fields are preserved unless explicitly removed in the patch.
    pub async fn migrate(
        &self,
        from: &MetaSchema,
        changes: impl IntoIterator<Item = (impl Into<String>, Option<MetaValue>)>,
    ) -> Result<(), Error> {
        from.check()?;
        let target = self.binding.definition();
        if from.name() != target.name() || from.version() >= target.version() {
            return Err(Error::InvalidArgument(
                "Migrate to a higher version of the same schema.".into(),
            ));
        }
        self.apply(
            self.binding.edits(changes, Some(from))?,
            Some(Revision::of(from)),
        )
        .await
    }

    async fn apply(&self, changes: Changes, from: Option<Revision>) -> Result<(), Error> {
        self.node
            .space
            .staged("edit metadata".into(), async |_, _, stage| {
                self.binding.write(stage, self.node.id, changes, from).await
            })
            .await
    }
}
