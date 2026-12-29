//! Upload handles are device-bound resumable reservations. Progress is durable
//! only after the corresponding bytes are flushed. A lost Finish response may
//! be retried without publishing another version.
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use fsync_proto::filesystem::{Entry, IN_FLIGHT, MAX_SIZE, PART, Reply, Target, UploadAttempt};
use rusqlite::{OptionalExtension, params};

use super::catalog::Catalog;
use super::error::{Fault, Result, valid_token};
use super::paths;
use crate::clock::DAY;

pub(super) type Principal = [u8; 48];

/// Bound the time an opportunistic batch spends holding the catalog.
/// Start with at most one full part, and forget speeds across idle periods.
#[derive(Default)]
pub(super) struct WriteRate(std::cell::Cell<Option<(Instant, u64)>>);

impl WriteRate {
    fn budget(&self, now: Instant) -> u64 {
        self.0
            .get()
            .filter(|(last, _)| now.saturating_duration_since(*last) < Duration::from_secs(5))
            .map_or(u64::from(PART), |(_, bytes)| bytes)
    }

    fn observe(&self, start: Instant, end: Instant, bytes: u64) {
        // A 250 ms target keeps the fair queue moving on a slow NAS.
        // The initiating part must always be allowed to finish on its own.
        let millis = end.duration_since(start).as_millis().max(1);
        let capacity = (u128::from(bytes) * 250 / millis).min(u128::from(PART) * IN_FLIGHT as u128);
        self.0.set(Some((end, capacity as u64)));
    }
}

fn batch_size(next: u64, through: u64, following: &[(u64, &[u8])]) -> usize {
    let mut pos = next;
    following
        .iter()
        .take(IN_FLIGHT - 1)
        .take_while(|&&(at, bytes)| {
            if at != pos || bytes.is_empty() || bytes.len() > PART as usize {
                return false;
            }
            pos += bytes.len() as u64;
            pos <= through
        })
        .count()
}

pub(super) enum Part {
    /// A durable reply for this request and the number of adjacent
    /// verified requests that shared both flushes with it.
    Stored(Reply, usize),
    Waiting(u64),
}

pub(super) struct Upload {
    pub(super) parent: u64,
    pub(super) name: String,
    pub(super) size: u64,
    pub(super) offset: u64,
    pub(super) replace: Option<Target>,
    pub(super) receipt: Option<String>,
    pub(super) modified: Option<i64>,
}

impl Catalog {
    pub(super) fn upload(&self, user: &Principal, key: &str) -> Result<Upload> {
        if !valid_token(key) {
            return Err(Fault::Missing);
        }
        let mut stmt = self.db.prepare_cached(
            "SELECT parent,name,size,offset,node,revision,receipt,modified FROM uploads
            WHERE handle=? AND principal=? AND expires>?",
        )?;
        stmt.query_row(params![key, user.as_slice(), self.clock.now_ms()], |r| {
            let node: Option<u64> = r.get(4)?;
            let revision: Option<u64> = r.get(5)?;
            Ok(Upload {
                parent: r.get(0)?,
                name: r.get(1)?,
                size: r.get(2)?,
                offset: r.get(3)?,
                replace: node
                    .zip(revision)
                    .map(|(node, revision)| Target { node, revision }),
                receipt: r.get(6)?,
                modified: r.get(7)?,
            })
        })
        .optional()?
        .ok_or(Fault::Missing)
    }
    pub fn expire(&self) -> Result<()> {
        self.db.execute(
            "DELETE FROM receipts WHERE expires<=?",
            [self.clock.now_ms()],
        )?;
        self.db.execute(
            "DELETE FROM uploads WHERE expires<=?",
            [self.clock.now_ms()],
        )?;
        Ok(())
    }
    pub fn begin(
        &self,
        user: &Principal,
        parent: u64,
        name: String,
        size: u64,
        replace: Option<Target>,
        modified: Option<i64>,
    ) -> Result<Reply> {
        paths::name(&name)?;
        if modified.is_some_and(|ms| ms.unsigned_abs() > 8_640_000_000_000_000) {
            return Err(Fault::Bad("Invalid modification time."));
        }
        if size > MAX_SIZE {
            return Err(Fault::Bad("File exceeds the maximum supported size."));
        }
        let (dir, old, prior) = if let Some(target) = replace {
            let (item, dir) = self.live(target)?;
            if item.entry.name != name
                || item.entry.parent != parent
                || item.entry.kind != fsync_proto::filesystem::Kind::File
            {
                return Err(Fault::Conflict);
            }
            let old = paths::regular(&dir, &name, &item.stamp)?;
            let prior = if item.entry.recoverable {
                0
            } else {
                item.entry.size
            };
            (dir, Some(old), prior)
        } else {
            (self.destination(parent, &name)?, None, 0)
        };
        self.expire()?;
        self.reserve_upload(user, size, prior)?;
        let key = self.allocate("work")?;
        let file = paths::exclusive(&self.dirs.work, &key)?;
        if super::attributes::restricted(&self.info, &file, &dir, old.as_ref())? {
            self.rehearse(&dir, old.as_ref())?;
        }
        file.sync_all()?;
        self.dirs.work.sync_all()?;
        self.atomic(||{
        self.db.execute(
            "INSERT INTO uploads(handle,principal,parent,name,size,offset,node,revision,expires,modified)
            VALUES(?,?,?,?,?,0,?,?,?,?)",
            params![
                key,
                user.as_slice(),
                parent,
                name,
                size,
                replace.map(|t| t.node),
                replace.map(|t| t.revision),
                self.clock.now_ms().saturating_add(DAY),modified
            ],
        )?;
        let reply=Reply::Upload {upload:key,offset:0};
        self.remember(&reply)?;
        Ok(reply)
        })
    }

    /// Apply the final owner, group and ACL to an empty private file. A
    /// refusal must not wait until all of a large upload has arrived. The
    /// real stage has to stay writable, so it cannot be used for this.
    fn rehearse(&self, dir: &std::fs::File, old: Option<&std::fs::File>) -> Result<()> {
        let key = self.allocate("work")?;
        let trial = paths::exclusive(&self.dirs.work, &key)?;
        let result = super::attributes::inherit(&self.info, &trial, dir, old);
        drop(trial);
        paths::unlink(&self.dirs.work, &key)?;
        self.db
            .execute("DELETE FROM reclaim WHERE kind='work' AND key=?", [key])?;
        result
    }

    pub fn uploads(&self, user: &Principal) -> Result<Reply> {
        use fsync_proto::filesystem::PendingUpload;
        let mut stmt=self.db.prepare_cached("SELECT handle,parent,name,size,offset,expires,node,revision,modified
            FROM uploads WHERE principal=? AND receipt IS NULL AND expires>? ORDER BY expires,handle LIMIT 64")?;
        let uploads = stmt
            .query_map(params![user.as_slice(), self.clock.now_ms()], |r| {
                let node: Option<u64> = r.get(6)?;
                let revision: Option<u64> = r.get(7)?;
                Ok(PendingUpload {
                    upload: r.get(0)?,
                    parent: r.get(1)?,
                    name: r.get(2)?,
                    size: r.get(3)?,
                    offset: r.get(4)?,
                    expires: r.get(5)?,
                    replace: node
                        .zip(revision)
                        .map(|(node, revision)| Target { node, revision }),
                    modified: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Reply::Uploads { uploads })
    }
    pub fn status(&self, user: &Principal, key: String) -> Result<Reply> {
        let upload = self.upload(user, &key)?;
        Ok(Reply::Upload {
            upload: key,
            offset: upload.offset,
        })
    }

    #[cfg(test)]
    pub fn part(&self, user: &Principal, key: String, offset: u64, bytes: &[u8]) -> Result<Reply> {
        match self.part_if_ready(user, key, offset, bytes, None, &[])? {
            Part::Stored(reply, _) => Ok(reply),
            Part::Waiting(_) => Err(Fault::Conflict),
        }
    }

    pub(super) fn part_if_ready(
        &self,
        user: &Principal,
        key: String,
        offset: u64,
        bytes: &[u8],
        stream: Option<&UploadAttempt>,
        following: &[(u64, &[u8])],
    ) -> Result<Part> {
        if bytes.is_empty() || bytes.len() > PART as usize || offset > MAX_SIZE {
            return Err(Fault::Bad("Invalid upload range."));
        }
        let upload = self.upload(user, &key)?;
        let next = offset + bytes.len() as u64;
        if upload.receipt.is_some() || next > upload.size {
            return Err(Fault::Conflict);
        }
        if let Some(s) = stream {
            if !valid_token(&s.id) || offset < s.start {
                return Err(Fault::Bad("Invalid upload stream."));
            }
            if s.start > upload.offset {
                return Err(Fault::Conflict);
            }
            // Two clients may have verified the same prefix. Never attach
            // one client's early-arriving suffix to the other's bytes.
            if upload.offset > s.start && !self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM upload_streams WHERE handle=? AND start=? AND attempt=?)",
                params![key,s.start,s.id], |r| r.get::<_,bool>(0)
            )? {
                return Err(Fault::Conflict);
            }
            if offset > upload.offset
                && offset - upload.offset <= (IN_FLIGHT - 1) as u64 * u64::from(PART)
            {
                return Ok(Part::Waiting(upload.offset));
            }
        }
        if offset > upload.offset {
            return Err(Fault::Conflict);
        }
        let file = paths::staged(&self.dirs.work, &key, true)?;
        if file.metadata()?.len() < upload.offset {
            return Err(Fault::State("missing staged data"));
        }
        // A reconnect can change the part size. A retry from the same
        // stream must match every previously accepted byte. It can only
        // append the unconfirmed suffix, never rewrite the durable prefix.
        let overlap = (upload.offset - offset).min(bytes.len() as u64) as usize;
        if overlap > 0 {
            if next > upload.offset && stream.is_none() {
                return Err(Fault::Conflict);
            }
            let mut prior = vec![0; overlap];
            file.read_exact_at(&mut prior, offset)?;
            if prior != bytes[..overlap] {
                return Err(Fault::Conflict);
            }
        }
        if overlap == bytes.len() {
            return Ok(Part::Stored(
                Reply::Upload {
                    upload: key,
                    offset: upload.offset,
                },
                0,
            ));
        }

        // On a fast link the next few signed PUTs can already be queued
        // behind this catalog lock. Append only a contiguous prefix from
        // the active stream. Never let a malformed tail invalidate the head.
        let started = Instant::now();
        let free = if self.info.min_free_bytes > 0 {
            self.available()?.saturating_sub(self.info.min_free_bytes)
        } else {
            MAX_SIZE
        };
        if next - upload.offset > free {
            return Err(Fault::Full);
        }
        let limit = upload
            .size
            .min(upload.offset + free.min(self.upload_rate.budget(started)));
        let planned = if stream.is_some() && overlap == 0 {
            batch_size(next, limit, following)
        } else {
            0
        };
        let mut through = next;
        let mut count = 0;
        file.write_all_at(&bytes[overlap..], upload.offset)?;
        for &(at, tail) in &following[..planned] {
            if let Err(e) = file.write_all_at(tail, at) {
                // Another writer may have consumed the available space.
                // Preserve successful parts only if the flush still succeeds.
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
                ) {
                    break;
                }
                return Err(e.into());
            }
            through += tail.len() as u64;
            count += 1;
        }
        // A failure before the SQLite commit leaves every unreported byte
        // outside the durable prefix. A retry overwrites that tail in place.
        file.sync_data()?;
        self.atomic(|| {
            match stream {
                Some(s) if offset == s.start => {
                    self.db.execute(
                        "INSERT OR REPLACE INTO upload_streams(handle,start,attempt) VALUES(?,?,?)",
                        params![key, s.start, s.id],
                    )?;
                }
                None => {
                    self.db
                        .execute("DELETE FROM upload_streams WHERE handle=?", [&key])?;
                }
                _ => {}
            }
            self.db.execute(
                "UPDATE uploads SET offset=?, expires=? WHERE handle=?",
                params![through, self.clock.now_ms().saturating_add(DAY), key],
            )?;
            Ok(())
        })?;
        self.upload_rate
            .observe(started, Instant::now(), through - upload.offset);
        Ok(Part::Stored(
            Reply::Upload {
                upload: key,
                offset: next,
            },
            count,
        ))
    }

    #[cfg(test)]
    pub fn finish(&self, user: &Principal, key: String, copy_as: Option<String>) -> Result<Entry> {
        self.finish_prepared(user, key, copy_as, super::transfer::Ready::default())
    }
    pub fn finish_prepared(
        &self,
        user: &Principal,
        key: String,
        copy_as: Option<String>,
        mut ready: super::transfer::Ready,
    ) -> Result<Entry> {
        let upload = self.upload(user, &key)?;
        if let Some(json) = &upload.receipt {
            return serde_json::from_str(json).map_err(|_| Fault::State("invalid upload receipt"));
        }
        if upload.offset != upload.size {
            return Err(Fault::Conflict);
        }
        let stage = paths::staged(&self.dirs.work, &key, false)?;
        if stage.metadata()?.len() != upload.size {
            return Err(Fault::Conflict);
        }
        ready.protect(self)?;
        let copied = if let Some((expected, object)) = ready.incoming {
            if paths::Stamp::require(&stage)? != expected {
                return Err(Fault::Conflict);
            }
            Some(object)
        } else {
            None
        };
        if let Some(time) = upload.modified {
            super::attributes::modified(&stage, time)?;
        }
        // The NFS client parks an unlinked file under a hidden .nfs
        // alias while any local descriptor remains open. Publication's
        // link/unlink fallback requires the staged inode to have one name.
        drop(stage);
        let (name, replace) = if let Some(name) = copy_as {
            (name, None)
        } else {
            (upload.name, upload.replace)
        };
        self.publish(key, upload.parent, name, replace, true, copied)
    }

    pub fn cancel(&self, user: &Principal, key: &str) -> Result<()> {
        self.atomic(|| {
            if self.upload(user, key)?.receipt.is_none() {
                self.db
                    .execute("DELETE FROM uploads WHERE handle=?", [key])?;
            }
            self.remember(&Reply::Done)
        })
    }

    /// Reclaim private entries for a bounded time. Returns `limit` if more
    /// work is due, so the caller can release the library in between.
    pub fn clean(&self, limit: usize) -> Result<usize> {
        // Same target as an upload batch, short of the 5 s request queue.
        let budget = paths::Budget::new(1024, Duration::from_millis(250));
        self.clean_with(limit, budget)
    }
    pub(super) fn clean_with(&self, limit: usize, mut budget: paths::Budget) -> Result<usize> {
        self.harvest(limit)?;
        let now = self.clock.now_ms();
        let mut stmt=self.db.prepare_cached("SELECT kind,key FROM reclaim WHERE retry<=?
            AND NOT EXISTS(SELECT 1 FROM pending)
            AND NOT EXISTS(SELECT 1 FROM displaced d WHERE d.key=reclaim.key)
            AND NOT EXISTS(SELECT 1 FROM quarantine q WHERE q.key=reclaim.key)
            AND NOT EXISTS(SELECT 1 FROM transferring t WHERE t.key=reclaim.key)
            AND NOT EXISTS(SELECT 1 FROM capturing c WHERE c.key=reclaim.key) ORDER BY retry,key LIMIT ?")?;
        let rows = stmt
            .query_map(params![now, limit], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() {
            return Ok(0);
        }
        self.atomic(||{
            let mut more = false;
            for (kind,key) in &rows{
                let result=match kind.as_str(){
                    "work"=>paths::prune_tree(&self.dirs.work,key,&mut budget),
                    "trash"=>paths::prune_tree(&self.dirs.trash,key,&mut budget),
                    "object"=>paths::prune_tree(&self.dirs.objects,key,&mut budget),
                    _=>Err(Fault::State("invalid cleanup kind")),
                };
                // The record stays until the last entry is gone.
                if matches!(result, Ok(false)) {
                    more = true;
                    break;
                }
                if let Err(e)=result{
                    tracing::warn!(space=%self.info.id,kind,error=%e,"private item cleanup deferred");
                    self.db.execute("UPDATE reclaim SET retry=? WHERE kind=? AND key=?",
                        params![now.saturating_add(60000),kind,key])?;
                }else{
                    self.db.execute("DELETE FROM reclaim WHERE kind=? AND key=?",params![kind,key])?;
                }
            }
            for dir in [&self.dirs.trash,&self.dirs.objects,&self.dirs.work]{dir.sync_all()?;}
            Ok(if more {limit} else {rows.len()})
        })
    }
}

/// Only a durable, immutable prefix can be checked. Reads and hashing run
/// outside the library lock and need at most one PART of scratch space.
pub(super) struct Prefix {
    file: std::fs::File,
    stamp: paths::Stamp,
    offset: u64,
    through: u64,
}

impl Catalog {
    pub(super) fn prefix(
        &self,
        user: &Principal,
        key: &str,
        offset: u64,
        through: u64,
    ) -> Result<Prefix> {
        let upload = self.upload(user, key)?;
        if upload.receipt.is_some() || through != upload.offset {
            return Err(Fault::Conflict);
        }
        if !offset.is_multiple_of(u64::from(PART)) || offset >= through {
            return Err(Fault::Bad("Invalid resume check range."));
        }
        let file = paths::staged(&self.dirs.work, key, false)?;
        let stamp = paths::Stamp::require(&file)?;
        if stamp.size < through {
            return Err(Fault::Conflict);
        }
        Ok(Prefix {
            file,
            stamp,
            offset,
            through,
        })
    }
}
impl Prefix {
    pub(super) fn checksums(self) -> Result<Reply> {
        use sha2::{Digest, Sha256};
        let mut checksums = Vec::new();
        let mut buffer = vec![0; (self.through - self.offset).min(u64::from(PART)) as usize];
        let mut pos = self.offset;
        while pos < self.through && checksums.len() < 16 {
            let n = (self.through - pos).min(u64::from(PART)) as usize;
            self.file.read_exact_at(&mut buffer[..n], pos)?;
            checksums.push(hex::encode(Sha256::digest(&buffer[..n])));
            pos += n as u64;
        }
        if paths::Stamp::require(&self.file)? != self.stamp {
            return Err(Fault::Conflict);
        }
        Ok(Reply::Checksums { checksums })
    }
}

#[test]
fn spare_space_and_recent_flush_speed_bound_only_followers() {
    let start = Instant::now();
    let rate = WriteRate::default();
    let bytes = u64::from(PART);
    let mut now = start;
    assert_eq!(rate.budget(now), bytes);
    now += Duration::from_millis(50);
    rate.observe(start, now, bytes);
    assert_eq!(rate.budget(now), bytes * IN_FLIGHT as u64);
    let slow = now + Duration::from_secs(2);
    rate.observe(now, slow, bytes);
    assert_eq!(rate.budget(slow), bytes / 8);
    assert_eq!(rate.budget(slow + Duration::from_secs(6)), bytes);
    let adjacent = &[(10, &b"abc"[..]), (13, &b"de"[..])];
    assert_eq!(batch_size(10, 8, adjacent), 0);
    assert_eq!(batch_size(10, 10, adjacent), 0);
    assert_eq!(batch_size(10, 12, adjacent), 0);
    assert_eq!(batch_size(10, 13, adjacent), 1);
    assert_eq!(batch_size(10, 15, adjacent), 2);
    let delayed = slow + Duration::from_millis(350);
    rate.observe(slow, delayed, 2);
    let budget = rate.budget(delayed);
    assert_eq!(budget, 1);
    assert_eq!(batch_size(7, 6 + budget, &[(7, b"h")]), 0);
}
