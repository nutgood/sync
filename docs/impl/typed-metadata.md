# Typed metadata for Rust applications

Run the field recordings demo from the workspace root.

```sh
cargo run -q -p fsync-e2e --example application
```

The [example](../../crates/fsync-e2e/examples/application.rs) starts a
temporary loopback server and enrolls two native clients with separate local
stores. The laptop assigns metadata to a cue sheet, subscribes to a
[view](views.md) and attaches a [blob](streams.md) reference. The phone
changes the rating and records plays offline. After reconnecting, the
clients check that their fields and local reducers agree. The laptop opens
the new signed log entries from a cursor and replays the reducer after a
checkpoint. The example uses temporary data and exits on a failed check.

## Define a schema

Draft 0.3 §13.2 makes typed metadata optional. A definition ships with the
application on each device, like a view in §9.1. Binding it to a space
requires no registration on the server.

```rust
use fsync_client::{
    MetaValue, PutOptions, PutSource,
    metadata::{MetaSchema, MetaType},
};

let tracks = space.define_metadata(
    MetaSchema::new("org.example.tracks", 1)
        .required("artist", MetaType::Text)
        .optional("rating", MetaType::Int)
        .optional("tags", MetaType::Text.list()),
)?;

let options = PutOptions {
    meta: vec![("artist".into(), MetaValue::Text("Nora Vale".into()))],
    ..Default::default()
};
tracks.validate(&options.meta)?;
let item = tracks.put("/track.cue", PutSource::Bytes(cue), options).await?;
let fields = item.typed_meta(&tracks)?;
fields.patch([
    ("rating", Some(MetaValue::Int(5))),
    ("tags", Some(MetaValue::List(vec![MetaValue::Text("live".into())]))),
]).await?;
assert_eq!(fields.get("rating").await?, Some(MetaValue::Int(5)));
fields.remove("rating").await?;
```

Use the same definition to bind a fresh handle after reopening the client.
A handle applies only to its device and space. For a mounted file, bind the
definition to the child space. `Metadata::put` refuses to cross a mount.

Schema names are nonblank UTF-8 up to 255 bytes. Choose a nonzero `u32`
version. Declare at least one unique field. Field names are 1–255 UTF-8
bytes and `fsync.` is reserved. Neither schema nor field names may contain
NUL. Available types are `Bool`, signed 64-bit `Int`, `Text`, `Bytes` and
homogeneous `List`. Use `.list()` to nest lists up to 16 levels. An empty
list is valid. A missing optional field differs from an invalid value.

## Read, diagnose and repair

- `Metadata::validate` checks complete input locally. `Metadata::put` takes
  all required fields and writes content and metadata in one batch.
  Replacing a file preserves omitted optional fields.
- `Node::typed_meta` uses the stable node ID. `get` and `read` validate the
  entire declared record. A missing optional field returns `None` from
  `get`. Undeclared names and invalid values yield `Error::InvalidArgument`.
- `inspect` returns a `Report` with the highest written revision, individually
  valid fields, and ordered diagnostics. A wrong list element identifies its
  position, such as `tags[1]`. Missing fields, unsupported encodings,
  incompatible revisions and mixed versions have distinct diagnostics.
- `set`, `remove` and `patch` check the result against the current provisional
  record under the space lock. Use one patch to repair multiple invalid
  fields together. A successful patch becomes one metadata operation.
  It creates no file version. Each encoded value is limited to 16 KiB and
  the entire node record must fit 64 KiB. A rejected patch queues nothing.
- Existing `Node::meta()`, transactions and raw `Space::put` remain
  permissive. Raw records with no schema marker are accepted when their
  declared values validate. A typed write stamps the record. Other
  applications' fields are ignored and preserved. Metadata names remain
  ordinary shared keys, so coordinate their meanings across applications.

## Change a definition

Applications identify a schema by name, version and the deterministic
fingerprint returned by `MetaSchema::code_hash`. The hash covers the sorted
field names, required flags, list depths and scalar types. Declaration
order does not matter. Increase the version when a definition changes.
Use the source definition to migrate a node explicitly.

```rust
let next = space.define_metadata(
    MetaSchema::new("org.example.tracks", 2)
        .required("artist", MetaType::Text)
        .required("rating", MetaType::Text),
)?;
item.typed_meta(&next)?.migrate(tracks.definition(), [
    ("rating", Some(MetaValue::Text("favorite".into()))),
    ("tags", None),
]).await?;
```

Migration checks the precise stored source revision and requires a higher
version of the same schema. It validates the resulting record and updates
the marker in the same signed batch. Removed declarations leave their
stored values in place unless the migration explicitly removes them.

A marker is an ordinary encrypted metadata entry under
`fsync.schema.v1.<name digest>.<eight lowercase hex version digits>`. Its
value encodes the 32-byte definition fingerprint. The definition itself
stays with the application. Only affected nodes receive markers. Raw
`Meta::all` omits reserved fields.

Distinct per-version keys let a client detect an older offline writer
returning after migration. Strict reads report `MixedVersions`. Inspect
the merged values and apply a patch using the highest revision to resolve
the disagreement. Field updates still follow the protocol's log order.
Two different definitions using one revision produce a fingerprint
conflict for readers whose local definition differs from the stored one.
Schema checks are application validation. Any authorized writer can still
use raw metadata, so validate untrusted input at application boundaries.

## Checks

```sh
cargo test -p fsync-client --lib -- metadata::
cargo test -p fsync-e2e --test e2e -- typed_metadata::
```
