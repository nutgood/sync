//! The embedded server holds the exact same upload reservation in memory
//! until the streamed request has been verified, staged or discarded.
use super::{ApiError, ApiResult, Bytes, PathBuf, Permit};

pub(in crate::http::storage) struct Spool {
    data: Vec<u8>,
    permit: Permit,
}

impl Spool {
    pub(in crate::http::storage) async fn create(
        _: PathBuf,
        mut permit: Permit,
    ) -> ApiResult<Self> {
        permit.freed = true;
        Ok(Self {
            data: Vec::new(),
            permit,
        })
    }

    pub(in crate::http::storage) async fn append(&mut self, b: &[u8]) -> ApiResult<()> {
        if b.len() as u64 > self.permit.bytes.saturating_sub(self.data.len() as u64) {
            return Err(ApiError::invalid("upload exceeds reservation"));
        }
        self.data.extend_from_slice(b);
        Ok(())
    }

    pub(in crate::http::storage) async fn read(
        &mut self,
        offset: u64,
        len: u64,
    ) -> ApiResult<Bytes> {
        let invalid = || ApiError::internal("spool range");
        let start = usize::try_from(offset).map_err(|_| invalid())?;
        let end =
            usize::try_from(offset.checked_add(len).ok_or_else(invalid)?).map_err(|_| invalid())?;
        Ok(Bytes::copy_from_slice(
            self.data.get(start..end).ok_or_else(invalid)?,
        ))
    }

    pub(in crate::http::storage) async fn close(self) {}
}
