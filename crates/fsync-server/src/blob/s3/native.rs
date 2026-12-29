//! Conditional operations on ordinary bucket keys. A disposable capability
//! check is mandatory: some compatible providers silently ignore If-Match.
use super::*;
use crate::pools::native::tree::{
    self, Checked, Digest, Failure, Known, Listing, Place, Revision, Staged, Watch,
};
use object_store::{
    ObjectMeta,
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

pub(super) struct Wire {
    objects: Arc<AmazonS3>,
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
            client,
            qualified: OnceCell::new(),
            exact_prefixes: OnceCell::new(),
        })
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
        match response.status() {
            StatusCode::PRECONDITION_FAILED | StatusCode::CONFLICT => Err(Failure::Changed),
            code if code.is_success() => Ok(()),
            _ => Err(Failure::Unavailable),
        }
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
                let mut rows = self.objects.list(Some(&folder));
                let listed = matches!(rows.next().await, Some(Ok(row)) if row.location == key)
                    && rows.next().await.is_none();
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

fn file(meta: ObjectMeta) -> Checked<Revision> {
    let tag = meta
        .e_tag
        .filter(|t| t.starts_with('"') && t.ends_with('"'))
        .ok_or(Failure::Unsupported)?;
    Ok(Revision {
        folder: false,
        size: meta.size,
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

fn insert(
    listing: &mut Listing,
    prefix: &Path,
    path: String,
    meta: ObjectMeta,
    is_dir: bool,
    watch: Option<&Watch>,
) -> Checked<()> {
    if let Some(watch) = watch {
        watch.check()?;
    }
    let usable = ordinary(prefix, &path).is_ok_and(|key| key == meta.location);
    let revision = if is_dir { Ok(directory()) } else { file(meta) };
    if !usable {
        // The same bytes under a tracked name were probably renamed.
        let identity = revision.map(|r| r.identity).unwrap_or_default();
        if !identity.is_empty() {
            listing.unnamed.insert(identity);
        }
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", &path));
        for folder in tree::ancestors(parent).filter(|p| ordinary(prefix, p).is_ok()) {
            listing
                .files
                .entry(folder.to_owned())
                .or_insert_with(directory);
        }
        listing.reject(tree::label(parent, name), Failure::Name);
        return Ok(());
    }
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

async fn vacant(store: &S3BlobStore, names: &[&str]) -> Checked<bool> {
    let _slot = store.permit().await.map_err(|_| Failure::Unavailable)?;
    for name in names {
        let prefix = store.prefix.clone().join(*name);
        if let Some(found) = store.objects.list(Some(&prefix)).next().await {
            found.map_err(|_| Failure::Incomplete)?;
            return Ok(false);
        }
    }
    Ok(true)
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
                if vacant(&store, used).await? {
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
            let mut objects = self.store.objects.list(Some(prefix));
            let start = format!("{prefix}/");
            while let Some(next) = objects.next().await {
                let meta = next.map_err(|_| Failure::Incomplete)?;
                let path = meta
                    .location
                    .as_ref()
                    .strip_prefix(&start)
                    .ok_or(Failure::Incomplete)?
                    .to_string();
                insert(&mut listing, prefix, path, meta, is_dir, watch)?;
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
    async fn has_children(&self, root: &Path, key: &Path) -> Checked<bool> {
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
        let mut rows = self.store.objects.list(Some(&prefix));
        while let Some(row) = rows.next().await {
            let other = row.map_err(|_| Failure::Incomplete)?.location;
            if other != *key && other.prefix_matches(key) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn confirm_missing(&self, path: &str) -> Checked<()> {
        self.store.check().await.map_err(|_| Failure::Identity)?;
        let _slot = self
            .store
            .permit()
            .await
            .map_err(|_| Failure::Unavailable)?;
        for root in [&self.files, &self.dirs] {
            let key = ordinary(root, path)?;
            match self.store.objects.head(&key).await {
                Err(Error::NotFound { .. }) => {}
                Ok(_) => return Err(Failure::Changed),
                Err(_) => return Err(Failure::Unavailable),
            }
            if self.has_children(root, &key).await? {
                return Err(Failure::Collision);
            }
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
        if file(result.meta.clone())? != *expected {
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
            if self.has_children(&self.files, &key).await?
                || self.has_children(&self.dirs, &marker).await?
            {
                return Err(Failure::Changed);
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
                (Some(_), Ok(meta)) => file(meta)?,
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
