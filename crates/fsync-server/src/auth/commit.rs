//! Authentication for bounded commits. Parsing and hashing the small body
//! requires no database access. Check the session and MAC in the mutation
//! transaction before reserving bytes or touching any space data.
use super::*;
use crate::domain::commit::Caller;
use crate::store::WriteTx;
use fsync_proto::api::COMMIT_BYTES;

pub(crate) struct CommitAuth {
    ip: IpAddr,
    headers: SessionHeaders,
    method: String,
    target: String,
    hash: [u8; 32],
    charged: bool,
}

impl CommitAuth {
    pub(crate) async fn read<T>(
        state: &AppState,
        request: Request,
        decode: impl FnOnce(&[u8]) -> ApiResult<T>,
    ) -> ApiResult<(Self, T)> {
        let (parts, body) = request.into_parts();
        let ip = client_ip(state, &parts.headers, &parts.extensions);
        // Public/unknown schemes were charged in middleware. This route
        // accepts no link bearer, even one with access to this space.
        match auth_scheme(&parts.headers) {
            AuthScheme::Session(_) => {}
            AuthScheme::Link(_) => {
                state
                    .limits()
                    .request(&format!("p:{ip}"), state.rate.ip_rate())
                    .await?;
                return Err(ApiError::unauthorized());
            }
            _ => return Err(ApiError::unauthorized()),
        }
        let parsed = SessionHeaders::parse(&parts.headers).and_then(|headers| {
            headers.check_skew(state.now_ms())?;
            Ok(headers)
        });
        let headers = match parsed {
            Ok(h) => h,
            Err(e) => {
                state
                    .limits()
                    .request(&format!("p:{ip}"), state.rate.ip_rate())
                    .await?;
                return Err(e);
            }
        };
        let data = read_body(&parts.headers, body, BodyLimit::new(COMMIT_BYTES as usize)).await;
        let decoded = data.and_then(|body| {
            let media = parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(';').next())
                .unwrap_or("")
                .trim();
            if !media.eq_ignore_ascii_case("application/cbor") {
                return Err(ApiError::invalid("Content-Type must be application/cbor"));
            }
            Ok((body_hash(&body), decode(&body)?))
        });
        // Failures that won't enter a write transaction must still count.
        // Cluster budgets live outside the transaction so rejected calls
        // consume their allowance even if the write rolls back.
        let charged = state.cfg.cluster && state.rate.enabled();
        if charged || decoded.is_err() {
            authenticate_session_headers(state, &parts).await?;
        }
        let (hash, input) = decoded?;
        Ok((
            Self {
                ip,
                headers,
                method: parts.method.to_string(),
                target: request_target(&parts),
                hash,
                charged,
            },
            input,
        ))
    }

    pub(crate) fn authenticate(
        &mut self,
        st: &AppState,
        tx: &mut dyn WriteTx,
        now: Ms,
    ) -> ApiResult<Caller> {
        let token = crate::ids::token_hash(&self.headers.token);
        let result = session::lookup_session_tx(&st.chains, tx, &token, now);
        // A serializable transaction may retry the closure. Recheck the
        // session on every attempt but debit the request only once.
        if !self.charged {
            let (key, rate) = match &result {
                Ok(found) => (
                    format!("a:{}", hex::encode(found.ctx.account_id)),
                    st.rate.account_rate(),
                ),
                Err(_) => (format!("p:{}", self.ip), st.rate.ip_rate()),
            };
            st.rate.check(&key, rate)?;
            self.charged = true;
        }
        let found = result?;
        self.headers
            .verify(&found.key, &self.method, &self.target, &self.hash)?;
        Ok(Caller::session(self.ip, found.ctx))
    }
}
