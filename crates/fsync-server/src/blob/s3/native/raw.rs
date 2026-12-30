//! Requests for keys which `object_store` cannot express. Its `Path` drops a
//! trailing slash, so the folder marker `a/` looks like a file `a`, and it
//! rejects a whole listing for one key such as `a//b`.
use super::*;
use object_store::{
    aws::AwsAuthorizer,
    client::{HttpRequest, HttpRequestBody},
};
use quick_xml::{Reader, escape::resolve_predefined_entity, events::Event};
use reqwest::{Response, Url, header::HeaderValue};

/// Far above 1000 keys of 1024 bytes, even if every byte is escaped.
const MAX_PAGE: usize = 16 * 1024 * 1024;
const RETRIES: u32 = 4;

/// One row of a listing, with the key exactly as the bucket holds it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Object {
    pub key: String,
    pub size: u64,
    pub tag: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Page {
    pub objects: Vec<Object>,
    /// The token of the following page.
    pub next: Option<String>,
}

/// Returns `None` for anything but one complete ListObjectsV2 document. The
/// serde reader trims text and would turn a file `a/ ` into the folder `a/`.
pub(super) fn parse(xml: &[u8]) -> Option<Page> {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().expand_empty_elements = true;
    let (mut objects, mut token, mut truncated) = (vec![], None, None);
    let (mut key, mut size, mut tag) = (None, None, None);
    let (mut open, mut text) = (Vec::<String>::new(), String::new());
    let mut closed = false;
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) => {
                if closed {
                    return None;
                }
                open.push(std::str::from_utf8(e.local_name().as_ref()).ok()?.into());
                text.clear();
            }
            Event::Text(e) => text.push_str(&e.decode().ok()?),
            Event::CData(e) => text.push_str(&e.decode().ok()?),
            Event::GeneralRef(e) => match e.resolve_char_ref().ok()? {
                Some(c) => text.push(c),
                None => text.push_str(resolve_predefined_entity(&e.decode().ok()?)?),
            },
            Event::End(_) => {
                let path: Vec<_> = open.iter().map(String::as_str).collect();
                let value = std::mem::take(&mut text);
                match path.as_slice() {
                    ["ListBucketResult"] => closed = true,
                    ["ListBucketResult", "IsTruncated"] => {
                        truncated = Some(value.trim().parse::<bool>().ok()?);
                    }
                    ["ListBucketResult", "NextContinuationToken"] => token = Some(value),
                    ["ListBucketResult", "Contents", "Key"] => key = Some(value),
                    ["ListBucketResult", "Contents", "Size"] => {
                        size = Some(value.trim().parse().ok()?);
                    }
                    ["ListBucketResult", "Contents", "ETag"] => tag = Some(value),
                    ["ListBucketResult", "Contents"] => objects.push(Object {
                        key: key.take()?,
                        size: size.take()?,
                        tag: tag.take(),
                    }),
                    _ => {}
                }
                open.pop();
            }
            Event::DocType(_) => return None,
            Event::Eof => break,
            _ => {}
        }
    }
    let next = token.filter(|t| !t.is_empty() && truncated != Some(false));
    // More keys without a way to reach them is not a complete listing.
    let complete = closed && open.is_empty() && (next.is_some() || truncated != Some(true));
    complete.then_some(Page { objects, next })
}

/// Every object inside a folder. An error never means that it is empty.
pub(super) struct Rows<'a> {
    wire: &'a Wire,
    prefix: String,
    page: std::vec::IntoIter<Object>,
    token: Option<String>,
    started: bool,
}

impl Rows<'_> {
    pub async fn next(&mut self) -> Checked<Option<Object>> {
        loop {
            if let Some(object) = self.page.next() {
                if !object.key.starts_with(&self.prefix) {
                    return Err(Failure::Incomplete);
                }
                return Ok(Some(object));
            }
            if self.started && self.token.is_none() {
                return Ok(None);
            }
            let page = self.wire.page(&self.prefix, self.token.as_deref()).await?;
            if self.started && page.next == self.token {
                return Err(Failure::Incomplete);
            }
            self.started = true;
            self.token = page.next;
            self.page = page.objects.into_iter();
        }
    }
}

async fn receive(mut response: Response) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(bytes) = response.chunk().await.ok()? {
        if body.len() + bytes.len() > MAX_PAGE {
            return None;
        }
        body.extend_from_slice(&bytes);
    }
    Some(body)
}

impl Wire {
    pub(super) fn rows(&self, folder: &Path) -> Rows<'_> {
        Rows {
            wire: self,
            prefix: format!("{folder}/"),
            page: vec![].into_iter(),
            token: None,
            started: false,
        }
    }

    /// The address `object_store` uses for a key, without any signature.
    async fn address(&self, key: &Path) -> Checked<Url> {
        let mut url = self
            .objects
            .signed_url(Method::GET, key, Duration::from_secs(60))
            .await
            .map_err(|_| Failure::Unavailable)?;
        url.set_query(None);
        Ok(url)
    }

    async fn send(&self, method: Method, url: Url, matching: Option<&str>) -> Checked<Response> {
        let credential = self
            .objects
            .credentials()
            .get_credential()
            .await
            .map_err(|_| Failure::Unavailable)?;
        let mut signed = HttpRequest::new(HttpRequestBody::empty());
        *signed.method_mut() = method.clone();
        *signed.uri_mut() = url.as_str().parse().map_err(|_| Failure::Unsupported)?;
        if let Some(tag) = matching {
            let tag = HeaderValue::from_str(tag).map_err(|_| Failure::Unsupported)?;
            signed.headers_mut().insert(IF_MATCH, tag);
        }
        AwsAuthorizer::new(&credential, "s3", &self.region)
            .try_authorize(&mut signed, None)
            .map_err(|_| Failure::Unavailable)?;
        self.client
            .request(method, url)
            .headers(signed.headers().clone())
            .timeout(Duration::from_secs(45))
            .send()
            .await
            .map_err(|_| Failure::Unavailable)
    }

    async fn page(&self, prefix: &str, token: Option<&str>) -> Checked<Page> {
        let mut url = self.address(&Path::ROOT).await?;
        let bucket = url.path().trim_end_matches('/').to_owned();
        url.set_path(&bucket);
        url.query_pairs_mut()
            .extend_pairs(token.map(|t| ("continuation-token", t)))
            .append_pair("list-type", "2")
            .append_pair("prefix", prefix);
        // A literal plus sign is already escaped. Not every provider reads
        // the remaining ones as spaces.
        let query = url.query().unwrap_or_default().replace('+', "%20");
        url.set_query(Some(&query));
        let mut attempt = 0;
        loop {
            if let Ok(response) = self.send(Method::GET, url.clone(), None).await {
                let status = response.status();
                if status.is_success() {
                    if let Some(body) = receive(response).await {
                        return parse(&body).ok_or(Failure::Incomplete);
                    }
                } else if !status.is_server_error()
                    && !matches!(
                        status,
                        StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
                    )
                {
                    return Err(Failure::Incomplete);
                }
            }
            if attempt == RETRIES {
                return Err(Failure::Incomplete);
            }
            tokio::time::sleep(Duration::from_millis(100 << attempt)).await;
            attempt += 1;
        }
    }

    /// Remove the marker another program stored for a folder, but only the
    /// exact object that was listed.
    pub(super) async fn remove_marker(&self, folder: &Path, tag: &str) -> Checked<()> {
        let mut url = self.address(folder).await?;
        let path = format!("{}/", url.path());
        url.set_path(&path);
        outcome(self.send(Method::DELETE, url, Some(tag)).await?.status())
    }
}
