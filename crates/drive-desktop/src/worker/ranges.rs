//! Bounded, version-checked reads for AVFoundation. No bearer URLs or local
//! HTTP server. A seek drops the pending read without cancelling other work.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use fsync_client::{SpaceId, VersionId};

const MAX_READ: u32 = 1024 * 1024;
const MAX_JOBS: usize = 4;

pub(super) struct Job {
    id: u64,
    route: (SpaceId, NodeId),
    visible: NodeId,
    version: VersionId,
    task: JoinHandle<()>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn end_of_range(offset: u64, length: u32, size: u64) -> Result<u64> {
    if length == 0 || length > MAX_READ || offset >= size || size - offset < u64::from(length) {
        return Err(message("Choose a valid file range up to 1 MB."));
    }
    Ok(offset + u64::from(length))
}

impl Worker {
    fn media_target(&self, node: NodeId, version: VersionId) -> Result<(Target, u64)> {
        self.phase_is(&["ready"])?;
        if self.profile()?.paused {
            return Err(message("Resume sync to stream this file."));
        }
        let item = self
            .items
            .iter()
            .find(|i| {
                i.id == node && i.file() && i.available && !i.conflict && i.version == Some(version)
            })
            .ok_or(Error::Changed)?;
        let target = self.target(node, false)?;
        cloud::require_ready(&target.space)?;
        Ok((target, item.size))
    }

    pub(super) fn read_range(
        &mut self,
        id: u64,
        ticket: String,
        node: NodeId,
        version: VersionId,
        offset: u64,
        length: u32,
    ) -> Result<()> {
        if ticket.is_empty()
            || ticket.len() > 64
            || self.ranges.contains_key(&ticket)
            || self.ranges.len() >= MAX_JOBS
        {
            return Err(message("Too many pending reads. Try again."));
        }
        let (target, size) = self.media_target(node, version)?;
        let end = end_of_range(offset, length, size)?;
        let route = (target.space.id(), target.node);
        let tx = self.tx.clone();
        let key = ticket.clone();
        let task = tokio::task::spawn_local(async move {
            let result = async {
                let file = cloud::node(&target.space, target.node).await?;
                let mut stream = file.read_current_range(version, (offset, end));
                let data = stream.read_to_end().await?;
                if data.len() != length as usize {
                    return Err(Error::Changed);
                }
                Ok(data)
            }
            .await;
            let _ = tx.send(Notice::RangeReady(key, id, result));
        });
        self.ranges.insert(
            ticket,
            Job {
                id,
                route,
                visible: node,
                version,
                task,
            },
        );
        Ok(())
    }

    pub(super) fn range_ready(
        &mut self,
        ticket: String,
        id: u64,
        result: Result<Vec<u8>>,
    ) -> Result<()> {
        if self.ranges.get(&ticket).is_none_or(|job| job.id != id) {
            return Ok(());
        }
        let Some(job) = self.ranges.remove(&ticket) else {
            return Ok(());
        };
        let reply = result.and_then(|data| {
            let (target, _) = self.media_target(job.visible, job.version)?;
            if job.route != (target.space.id(), target.node) {
                return Err(Error::Changed);
            }
            Ok(json!({"rangeData": STANDARD.encode(data)}))
        });
        self.respond(id, reply)?;
        Ok(())
    }

    pub(super) fn cancel_range(&mut self, ticket: &str) -> Result<()> {
        if let Some(job) = self.ranges.remove(ticket) {
            self.respond(job.id, Ok(json!({"cancelled": true})))?;
        }
        Ok(())
    }

    pub(super) fn cancel_ranges(&mut self) -> Result<()> {
        for job in std::mem::take(&mut self.ranges).values() {
            self.respond(job.id, Ok(json!({"cancelled": true})))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_bounded_ranges_include_the_last_byte_without_overflow() {
        assert_eq!(
            end_of_range(0, MAX_READ, 1 << 36).unwrap(),
            u64::from(MAX_READ)
        );
        assert_eq!(end_of_range(u64::MAX - 1, 1, u64::MAX).unwrap(), u64::MAX);
        assert!(end_of_range(0, 1, 0).is_err());
        assert!(end_of_range(0, 0, 1).is_err());
        assert!(end_of_range(0, MAX_READ + 1, u64::MAX).is_err());
        assert!(end_of_range(u64::MAX - 1, 2, u64::MAX).is_err());
        assert!(end_of_range(u64::MAX, 1, u64::MAX).is_err());
    }
}
