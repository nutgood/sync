//! Conditional operations on ordinary bucket keys. A disposable capability
//! check is mandatory: some compatible providers silently ignore If-Match.
use super::*;
use crate::pools::native::tree::{
    self, Checked, Digest, Failure, Known, Listing, Place, Revision, Staged, Watch,
};
use object_store::{
    aws::AmazonS3,
    signer::{SignedUrlOptions, Signer},
};
use reqwest::{
    Method, StatusCode,
    header::{CONTENT_LENGTH, IF_MATCH, IF_NONE_MATCH},
};
use std::{
    io::{Seek, Write},
    time::Duration,
};
use tokio::sync::OnceCell;

mod raw;
use raw::Object;

pub(super) struct Wire {
    objects: Arc<AmazonS3>,
    region: String,
    client: reqwest::Client,
    qualified: OnceCell<()>,
    /// Whether a listing accepts every character of a prefix.
    exact_prefixes: OnceCell<bool>,
}

impl Wire {
    pub(super) async fn new(cfg: &S3Config, objects: Arc<AmazonS3>) -> Result<Self, BlobError> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(!cfg.allow_http)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(600));
        if let Some(ca) = &cfg.ca_file {
            let pem = tokio::fs::read(ca)
                .await
                .map_err(|_| BlobError::Config("cannot read S3 CA file"))?;
            builder = builder.add_root_certificate(
                reqwest::Certificate::from_pem(&pem)
                    .map_err(|_| BlobError::Config("invalid S3 CA certificate"))?,
            );
        }
        let client = builder
            .build()
            .map_err(|_| BlobError::Config("cannot initialize native S3"))?;
        Ok(Self {
            objects,
            region: cfg.region.clone(),
            client,
            qualified: OnceCell::new(),
            exact_prefixes: OnceCell::new(),
        })
    }
}

fn outcome(status: StatusCode) -> Checked<()> {
    match status {
        StatusCode::PRECONDITION_FAILED | StatusCode::CONFLICT => Err(Failure::Changed),
        code if code.is_success() => Ok(()),
        _ => Err(Failure::Unavailable),
    }
}

impl Wire {
    /// Use conditional single-object requests. The URL is built by the same
    /// credential provider as the managed pool, stays local and is never logged.
    async fn request(
        &self,
        key: &Path,
        expected: Option<&str>,
        data: Option<&Staged>,
    ) -> Checked<()> {
        let (header, value) = match expected {
            Some(tag) if !tag.is_empty() && tag != "*" => (IF_MATCH, tag),
            None if data.is_some() => (IF_NONE_MATCH, "*"),
            _ => return Err(Failure::Unsupported),
        };
        let method = if data.is_some() {
            Method::PUT
        } else {
            Method::DELETE
        };
        let options = SignedUrlOptions::new().with_signed_header(
            header.clone(),
            value.parse().map_err(|_| Failure::Unsupported)?,
        );
        let url = self
            .objects
            .signed_url_opts(method.clone(), key, Duration::from_secs(900), &options)
            .await
            .map_err(|_| Failure::Unavailable)?;
        let mut request = self.client.request(method, url).header(header, value);
        if let Some(bytes) = data {
            // Single-part PutObject is the portable conditional write. Do
            // not silently drop the condition on multipart completion.
            if bytes.size > 5 * 1024 * 1024 * 1024 {
                return Err(Failure::Unsupported);
            }
            let file = tokio::fs::File::from_std(bytes.reader()?);
            request = request.header(CONTENT_LENGTH, bytes.size).body(file);
        }
        let response = request.send().await.map_err(|_| Failure::Unavailable)?;
        outcome(response.status())
    }

    /// Some S3 implementations disagree on escaping spaces and plus signs in
    /// a ListObjects prefix and return an empty listing. Find one probe with
    /// every kind of character before trusting such a prefix.
    async fn exact_prefixes(&self, prefix: &Path, scratch: &std::path::Path) -> Checked<bool> {
        self.exact_prefixes
            .get_or_try_init(|| async {
                let id = crate::ids::random_bytes::<16>().map_err(|_| Failure::Unavailable)?;
                let folder = Path::parse(format!(
                    "{prefix}/checks/{} + !\"#$%&'()*,:;<=>?@[]^`{{|}}\u{e9}\u{65e5}",
                    hex::encode(id)
                ))
                .map_err(|_| Failure::Unsupported)?;
                let key = folder.clone().join("probe");
                let empty = Staged::new(scratch)?;
                // A provider that rejects the name just keeps the slow path.
                if self.request(&key, None, Some(&empty)).await.is_err() {
                    let _ = self.objects.delete(&key).await;
                    return Ok(false);
                }
                let tag = self
                    .objects
                    .head(&key)
                    .await
                    .map_err(|_| Failure::Unavailable)?
                    .e_tag
                    .ok_or(Failure::Unsupported)?;
                let mut rows = self.rows(&folder);
                let listed = matches!(rows.next().await, Ok(Some(row)) if row.key == key.as_ref())
                    && rows.next().await == Ok(None);
                self.request(&key, Some(&tag), None).await?;
                Ok(listed)
            })
            .await
            .copied()
    }

    async fn qualify(&self, prefix: &Path, scratch: &std::path::Path) -> Checked<()> {
        self.qualified
            .get_or_try_init(|| async {
                let probe = crate::ids::random_bytes::<16>().map_err(|_| Failure::Unavailable)?;
                let key = prefix.clone().join("checks").join(hex::encode(probe));
                let original = Staged::from_reader(scratch, &mut b"one".as_slice())?;
                let replacement = Staged::from_reader(scratch, &mut b"two".as_slice())?;
                let attempt = async {
                    self.request(&key, None, Some(&original)).await?;
                    let tag = self
                        .objects
                        .head(&key)
                        .await
                        .map_err(|_| Failure::Unavailable)?
                        .e_tag
                        .ok_or(Failure::Unsupported)?;
                    let wrong = Some("\"00000000000000000000000000000000\"");
                    for (expected, body) in [
                        (None, Some(&replacement)),
                        (wrong, Some(&replacement)),
                        (wrong, None),
                    ] {
                        if self.request(&key, expected, body).await != Err(Failure::Changed) {
                            return Err(Failure::Unsupported);
                        }
                    }
                    self.request(&key, Some(&tag), Some(&replacement)).await?;
                    let new_tag = self
                        .objects
                        .head(&key)
                        .await
                        .map_err(|_| Failure::Unavailable)?
                        .e_tag
                        .ok_or(Failure::Unsupported)?;
                    if new_tag == tag {
                        return Err(Failure::Unsupported);
                    }
                    self.request(&key, Some(&new_tag), None).await?;
                    if !matches!(self.objects.head(&key).await, Err(Error::NotFound { .. })) {
                        return Err(Failure::Unsupported);
                    }
                    Ok(())
                }
                .await;
                if attempt.is_err() {
                    // Only the fresh private probe key, never an ordinary file.
                    let _ = self.objects.delete(&key).await;
                }
                attempt
            })
            .await?;
        Ok(())
    }
}

pub(crate) struct Keys {
    pub scratch: tempfile::TempDir,
    store: S3BlobStore,
    wire: Arc<Wire>,
    files: Path,
    dirs: Path,
    pub identity: String,
}

fn file(size: u64, tag: Option<String>) -> Checked<Revision> {
    let tag = tag
        .filter(|t| t.starts_with('"') && t.ends_with('"'))
        .ok_or(Failure::Unsupported)?;
    Ok(Revision {
        folder: false,
        size,
        identity: tag.clone(),
        tag,
        version: None,
    })
}

fn directory() -> Revision {
    Revision {
        folder: true,
        identity: String::new(),
        size: 0,
        tag: String::new(),
        version: None,
    }
}

fn ordinary(root: &Path, path: &str) -> Checked<Path> {
    tree::parts(path)?;
    let raw = format!("{root}/{path}");
    if raw.len() > 1024 {
        return Err(Failure::Unsupported);
    }
    let key = Path::parse(&raw).map_err(|_| Failure::Unsupported)?;
    if key.as_ref() != raw {
        return Err(Failure::Unsupported);
    }
    Ok(key)
}

/// Storage consoles save a folder as an empty object whose key ends in a
/// slash. Only that exact shape is a folder. The same key with contents, or
/// one without a usable path, is reported and never changed.
fn insert(
    listing: &mut Listing,
    prefix: &Path,
    object: Object,
    is_dir: bool,
    watch: Option<&Watch>,
) -> Checked<()> {
    if let Some(watch) = watch {
        watch.check()?;
    }
    let Object { key, size, tag } = object;
    let full = key
        .strip_prefix(prefix.as_ref())
        .and_then(|rest| rest.strip_prefix('/'))
        .ok_or(Failure::Incomplete)?;
    if full.is_empty() && size == 0 {
        // The marker of the root itself.
        return Ok(());
    }
    let (path, slash) = match full.strip_suffix('/') {
        Some(folder) => (folder, true),
        None => (full, false),
    };
    let marker = slash && size == 0;
    let usable = ordinary(prefix, path).is_ok();
    // Public objects are listed first. Only a zero-byte entry in Sync's
    // private directory index can yield to a file at the exact same path.
    // Public slash keys and children under either prefix still collide.
    if is_dir
        && usable
        && !slash
        && size == 0
        && watch.is_none()
        && listing.files.get(path).is_some_and(|old| !old.folder)
    {
        match file(size, tag) {
            Ok(marker) => {
                listing.markers.insert(path.into(), marker.tag);
            }
            Err(e) => listing.reject(path, e),
        }
        return Ok(());
    }
    let revision = if is_dir || marker {
        Ok(directory())
    } else {
        file(size, tag)
    };
    if !usable || (slash && !marker) {
        // The same bytes under a tracked name were probably renamed.
        let identity = revision.map(|r| r.identity).unwrap_or_default();
        if !identity.is_empty() {
            listing.unnamed.insert(identity);
        }
        // An unusable name can still be inside usable folders, and a slash
        // at the end means that the whole path is one.
        let parent = if slash {
            path
        } else {
            path.rsplit_once('/').map_or("", |(parent, _)| parent)
        };
        for folder in tree::ancestors(parent).filter(|p| ordinary(prefix, p).is_ok()) {
            listing
                .files
                .entry(folder.to_owned())
                .or_insert_with(directory);
        }
        // The complete path keeps its empty parts, so that it can never
        // equal a usable one.
        let (label, why) = match full {
            "" => ("/".into(), Failure::Unsupported),
            _ if usable => (tree::label("", full), Failure::Unsupported),
            _ => (tree::label("", full), Failure::Name),
        };
        listing.reject(label, why);
        return Ok(());
    }
    let (path, is_dir) = (path.to_owned(), is_dir || marker);
    // A bucket can hold both `a` and `a/b`. Neither can be placed.
    for parent in tree::ancestors(&path).skip(1) {
        let entry = match listing.files.entry(parent.to_owned()) {
            std::collections::btree_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::btree_map::Entry::Vacant(v) => {
                let folder = directory();
                if let Some(watch) = watch {
                    watch.found(&folder)?;
                }
                v.insert(folder)
            }
        };
        if !entry.folder {
            listing.problems.insert(parent, Some(Failure::Collision));
        }
    }
    match revision {
        Err(why) => listing.reject(path, why),
        Ok(revision) => {
            if let Some(watch) = watch
                && !listing.files.contains_key(&path)
            {
                watch.found(&revision)?;
            }
            if let Some(old) = listing.files.insert(path.clone(), revision)
                && (!old.folder || !is_dir)
            {
                listing.reject(path, Failure::Collision);
            }
        }
    }
    Ok(())
}

async fn vacant(store: &S3BlobStore, wire: &Wire, names: &[&str]) -> Checked<bool> {
    let _slot = store.permit().await.map_err(|_| Failure::Unavailable)?;
    for name in names {
        let folder = store.prefix.clone().join(*name);
        if wire.rows(&folder).next().await?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What a bucket holds below a folder's name.
#[derive(Default)]
struct Inside {
    /// The folder's own marker, stored by another program.
    marker: Option<Object>,
    contents: bool,
}

impl Keys {
    pub async fn open(
        store: S3BlobStore,
        known: Known<'_>,
        source: Option<&str>,
        scratch: tempfile::TempDir,
    ) -> Checked<Self> {
        let wire = store.native.clone().ok_or(Failure::Unsupported)?;
        store.check().await.map_err(|_| Failure::Identity)?;
        wire.qualify(&store.prefix, scratch.path()).await?;
        let place = match known {
            Known::Root(identity) => Place::of(identity)?,
            Known::First(placement) => {
                let used: &[&str] = match source {
                    Some(_) => &["directories"],
                    None => &["directories", "files"],
                };
                if vacant(&store, &wire, used).await? {
                    Place::ORIGINAL
                } else {
                    Place::returned(placement)
                }
            }
        };
        let identity = place.identify(blake3::hash(&store.identity).to_hex().to_string());
        if matches!(known, Known::Root(k) if k != identity) {
            return Err(Failure::Identity);
        }
        let private = match place.directory() {
            Some(name) => store.prefix.clone().join(name),
            None => store.prefix.clone(),
        };
        let files = match source {
            Some(prefix) => Path::parse(prefix).map_err(|_| Failure::Unsupported)?,
            None => private.clone().join("files"),
        };
        let dirs = private.join("directories");
        let keys = Self {
            scratch,
            store,
            wire,
            files,
            dirs,
            identity,
        };
        if source.is_none()
            && matches!(known, Known::First(_))
            && !keys.list(None).await?.complete()?.is_empty()
        {
            return Err(Failure::Identity);
        }
        Ok(keys)
    }

    pub async fn check(&self) -> Checked<()> {
        BlobStore::check(&self.store)
            .await
            .map_err(|_| Failure::Identity)
    }

    /// Walk the whole prefix. A key which cannot be used is reported and
    /// skipped. An incomplete response is still an error for all of it.
    pub async fn list(&self, watch: Option<&Watch>) -> Checked<Listing> {
        self.check().await?;
        let mut listing = Listing::default();
        let _slot = self
            .store
            .permit()
            .await
            .map_err(|_| Failure::Unavailable)?;
        for (prefix, is_dir) in [(&self.files, false), (&self.dirs, true)] {
            let mut rows = self.wire.rows(prefix);
            while let Some(object) = rows.next().await? {
                insert(&mut listing, prefix, object, is_dir, watch)?;
                if watch.is_some() && !listing.problems.is_empty() {
                    return Err(listing
                        .problems
                        .issues()
                        .next()
                        .map_or(Failure::Incomplete, |(_, e)| e));
                }
            }
        }
        listing.prune();
        Ok(listing)
    }

    /// Never interpret an error or a misread prefix as an empty list. Without
    /// exact prefixes, list the closest folder with a plain name instead and
    /// compare path parts.
    async fn inside(&self, root: &Path, key: &Path) -> Checked<Inside> {
        let plain = |s: &str| {
            s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-~".contains(&b))
        };
        let prefix = if plain(key.as_ref())
            || self
                .wire
                .exact_prefixes(&self.store.prefix, self.scratch.path())
                .await?
        {
            key.clone()
        } else {
            let mut folder = key.as_ref();
            while folder.len() > root.as_ref().len() && !plain(folder) {
                folder = folder.rsplit_once('/').map_or("", |(parent, _)| parent);
            }
            Path::parse(folder).map_err(|_| Failure::Unsupported)?
        };
        let start = format!("{key}/");
        let mut found = Inside::default();
        let mut rows = self.wire.rows(&prefix);
        while let Some(object) = rows.next().await? {
            if object.key == start {
                found.marker = Some(object);
            } else if object.key.starts_with(&start) {
                found.contents = true;
                break;
            }
        }
        Ok(found)
    }

    pub async fn confirm_missing(&self, path: &str) -> Checked<()> {
        self.confirm(path, None, None, false).await
    }

    /// Check both key spaces. A file can coexist with a prefix of the
    /// same name on S3, in which case neither may replace the other.
    pub async fn confirm(
        &self,
        path: &str,
        expected: Option<&Revision>,
        private: Option<&str>,
        confirmed: bool,
    ) -> Checked<()> {
        self.store.check().await.map_err(|_| Failure::Identity)?;
        let _slot = self
            .store
            .permit()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let key = ordinary(&self.files, path)?;
        let want_file = expected.filter(|e| !e.folder);
        match self.store.objects.head(&key).await {
            Err(Error::NotFound { .. }) if want_file.is_none() => {}
            Ok(meta) if want_file.is_some() => {
                if Some(&file(meta.size, meta.e_tag)?) != want_file {
                    return Err(Failure::Changed);
                }
            }
            Ok(_) | Err(Error::NotFound { .. }) => return Err(Failure::Changed),
            Err(_) => return Err(Failure::Unavailable),
        }
        let want_folder = expected.is_some_and(|e| e.folder);
        let marker = ordinary(&self.dirs, path)?;
        match self.store.objects.head(&marker).await {
            Err(Error::NotFound { .. }) if private.is_none() => {}
            Ok(_) if want_folder => return Ok(()),
            Ok(meta)
                if want_file.is_some()
                    && meta.size == 0
                    && private.is_some()
                    && meta.e_tag.as_deref() == private => {}
            Ok(_) | Err(Error::NotFound { .. }) => return Err(Failure::Changed),
            Err(_) => return Err(Failure::Unavailable),
        }
        for (root, key) in [(&self.files, &key), (&self.dirs, &marker)] {
            let inside = self.inside(root, key).await?;
            if inside.contents || inside.marker.is_some() {
                return if want_folder {
                    Ok(())
                } else {
                    Err(Failure::Collision)
                };
            }
        }
        if want_folder {
            return Err(Failure::Changed);
        }
        if confirmed && let Some(tag) = private {
            self.wire.request(&marker, Some(tag), None).await?;
        }
        Ok(())
    }

    pub async fn read(&self, path: &str, expected: &Revision) -> Checked<Staged> {
        let key = ordinary(&self.files, path)?;
        let _slot = self
            .store
            .permit()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let opts = GetOptions::new().with_if_match(Some(expected.tag.clone()));
        let result = self
            .store
            .objects
            .get_opts(&key, opts)
            .await
            .map_err(|_| Failure::Changed)?;
        if file(result.meta.size, result.meta.e_tag.clone())? != *expected {
            return Err(Failure::Changed);
        }
        let mut stage = Staged::new(self.scratch.path())?;
        let mut hash = blake3::Hasher::new();
        let mut stream = result.into_stream();
        while let Some(buf) = stream.next().await {
            let buf = buf.map_err(|_| Failure::Unavailable)?;
            hash.update(&buf);
            stage.file.write_all(&buf)?;
            stage.size += buf.len() as u64;
        }
        if stage.size != expected.size {
            return Err(Failure::Changed);
        }
        stage.file.rewind()?;
        stage.digest = *hash.finalize().as_bytes();
        Ok(stage)
    }

    /// A prefix discovered through its children has no life of its own.
    /// Keep it visible if Drive is about to remove its last child. Do not
    /// shadow a marker that another application owns.
    pub async fn keep_folder(&self, path: &str) -> Checked<()> {
        self.store.check().await.map_err(|_| Failure::Identity)?;
        let _slot = self
            .store
            .permit()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let marker = ordinary(&self.dirs, path)?;
        match self.store.objects.head(&marker).await {
            Ok(_) => return Ok(()),
            Err(Error::NotFound { .. }) => {}
            Err(_) => return Err(Failure::Unavailable),
        }
        let key = ordinary(&self.files, path)?;
        match self.store.objects.head(&key).await {
            Err(Error::NotFound { .. }) => {}
            Ok(_) => return Err(Failure::Collision),
            Err(_) => return Err(Failure::Unavailable),
        }
        let files = self.inside(&self.files, &key).await?;
        let dirs = self.inside(&self.dirs, &marker).await?;
        if files.marker.is_some() || dirs.marker.is_some() {
            return Ok(());
        }
        if !files.contents && !dirs.contents {
            // An outside writer has already removed the whole prefix.
            return Err(Failure::Changed);
        }
        self.wire
            .request(&marker, None, Some(&Staged::new(self.scratch.path())?))
            .await
    }

    pub async fn mkdir(&self, path: &str) -> Checked<Revision> {
        self.confirm_missing(path).await?;
        let key = ordinary(&self.dirs, path)?;
        let _slot = self
            .store
            .permit()
            .await
            .map_err(|_| Failure::Unavailable)?;
        self.wire
            .request(&key, None, Some(&Staged::new(self.scratch.path())?))
            .await?;
        Ok(directory())
    }

    pub async fn change(
        &self,
        path: &str,
        expected: Option<(&Revision, Digest)>,
        next: Option<&Staged>,
    ) -> Checked<Option<Revision>> {
        self.store.check().await.map_err(|_| Failure::Identity)?;
        let key = ordinary(&self.files, path)?;
        if expected.is_some_and(|(e, _)| e.folder) {
            if next.is_some() {
                return Err(Failure::Changed);
            }
            let _slot = self
                .store
                .permit()
                .await
                .map_err(|_| Failure::Unavailable)?;
            let marker = ordinary(&self.dirs, path)?;
            let mut foreign = vec![];
            for (root, folder) in [(&self.files, &key), (&self.dirs, &marker)] {
                let inside = self.inside(root, folder).await?;
                if inside.contents {
                    return Err(Failure::Changed);
                }
                if let Some(object) = inside.marker {
                    if object.size != 0 {
                        return Err(Failure::Changed);
                    }
                    foreign.push((folder, file(object.size, object.tag)?.tag));
                }
            }
            // Virtual S3 directories only need a private marker when empty.
            match self.store.objects.head(&marker).await {
                Ok(meta) => {
                    self.wire
                        .request(&marker, meta.e_tag.as_deref(), None)
                        .await?
                }
                Err(Error::NotFound { .. }) => {}
                Err(_) => return Err(Failure::Unavailable),
            }
            // Otherwise the folder would come back with the next listing.
            for (folder, tag) in foreign {
                self.wire.remove_marker(folder, &tag).await?;
            }
            return Ok(None);
        }
        if expected.is_none() {
            self.confirm_missing(path).await?;
        }
        let tag = expected.map(|(v, _)| v.tag.as_str());
        let new = {
            let _slot = self
                .store
                .permit()
                .await
                .map_err(|_| Failure::Unavailable)?;
            self.wire.request(&key, tag, next).await?;
            match (next, self.store.objects.head(&key).await) {
                (None, Err(Error::NotFound { .. })) => return Ok(None),
                (Some(_), Ok(meta)) => file(meta.size, meta.e_tag)?,
                _ => return Err(Failure::Changed),
            }
        };
        if Some(self.read(path, &new).await?.digest) != next.map(|n| n.digest) {
            return Err(Failure::Changed);
        }
        Ok(Some(new))
    }
}

#[cfg(test)]
mod tests;
