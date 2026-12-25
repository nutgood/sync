//! Copy verified bytes through the destination's regular writer. Storage
//! identifiers, permissions and version history never cross the boundary.
use crate::{
    ByteSource, Confidentiality, Error, HostError, LocalFuture, Node, PutOptions, PutSource,
    ReadStream, VersionId,
};

struct CopySource {
    input: ReadStream,
    pending: std::vec::IntoIter<u8>,
    left: Option<u64>,
}

impl ByteSource for CopySource {
    fn size_hint(&self) -> Option<u64> {
        self.left
    }

    fn read<'a>(&'a mut self, buf: &'a mut [u8]) -> LocalFuture<'a, Result<usize, HostError>> {
        Box::pin(async move {
            if buf.is_empty() {
                return Ok(0);
            }
            while self.pending.len() == 0 {
                match self.input.next().await {
                    Some(Ok(bytes)) => self.pending = bytes.into_iter(),
                    Some(Err(Error::Host(e))) => return Err(e),
                    Some(Err(e)) => return Err(HostError::Other(e.to_string())),
                    None if self.left.is_some_and(|n| n != 0) => {
                        return Err(HostError::Other("Incomplete source file".into()));
                    }
                    None => return Ok(0),
                }
            }
            let take = self.pending.len().min(buf.len());
            buf[..take].copy_from_slice(&self.pending.as_slice()[..take]);
            self.pending.nth(take - 1);
            if let Some(left) = &mut self.left {
                *left = left.checked_sub(take as u64).ok_or_else(|| {
                    HostError::Other("Source file exceeded its declared size".into())
                })?;
            }
            Ok(take)
        })
    }
}

impl Node {
    /// Copy one file revision to a new name. A stale source, a destination
    /// with the wrong confidentiality or a name collision fails the copy.
    /// The source stays intact. Only the current content, media type and
    /// modification time are copied, using bounded memory and a fresh ID.
    pub async fn copy_file_to(
        &self,
        version: VersionId,
        folder: &Node,
        name: &str,
        destination: Confidentiality,
    ) -> Result<Node, Error> {
        folder.space().require_confidentiality(destination)?;
        let (source, input) = self.read_snapshot().await?;
        if source.version != Some(version) {
            return Err(crate::stale_write());
        }
        let data = PutSource::reader(CopySource {
            input,
            pending: Vec::new().into_iter(),
            left: source.size,
        });
        let options = PutOptions {
            media_type: source.media_type,
            mtime_ms: source.mtime_ms.and_then(|ms| ms.try_into().ok()),
            ..Default::default()
        };
        folder.create_file_streaming(name, data, options).await
    }
}
