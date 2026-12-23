//! Verify the verbose DeleteObjects receipt before object_store maps it to
//! per-key results. In 0.14.2 every requested key starts out as a success
//! unless the XML explicitly lists it as an error. A silent omission must
//! never release an outstanding deletion from the database.
use futures_util::StreamExt;
use object_store::{
    ClientOptions,
    client::{
        HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse,
        HttpService, ReqwestConnector,
    },
};
use serde::Deserialize;
use std::collections::HashSet;

#[derive(Debug)]
pub(super) struct CheckedConnector;

impl HttpConnector for CheckedConnector {
    fn connect(&self, options: &ClientOptions) -> object_store::Result<HttpClient> {
        let client = ReqwestConnector::default().connect(options)?;
        Ok(HttpClient::new(Checked(client)))
    }
}

#[derive(Debug)]
struct Checked(HttpClient);

fn invalid() -> HttpError {
    HttpError::new(
        HttpErrorKind::Decode,
        std::io::Error::other("invalid S3 multi-object deletion receipt"),
    )
}

#[derive(Deserialize)]
enum Document {
    Delete {
        #[serde(rename = "Object")]
        objects: Vec<Item>,
    },
    DeleteResult {
        #[serde(rename = "$value")]
        results: Vec<Outcome>,
    },
}

#[derive(Deserialize)]
struct Item {
    #[serde(rename = "Key")]
    key: String,
}

#[derive(Deserialize)]
enum Outcome {
    Deleted(Item),
    Error(Item),
}

fn parse(bytes: &[u8]) -> Result<Document, HttpError> {
    // Consume the entire response, including any unexpected second root.
    let [doc]: [Document; 1] = quick_xml::de::from_reader::<_, Vec<Document>>(bytes)
        .map_err(|_| invalid())?
        .try_into()
        .map_err(|_| invalid())?;
    Ok(doc)
}

fn verify(sent: &[u8], received: &[u8]) -> Result<(), HttpError> {
    let (Document::Delete { objects }, Document::DeleteResult { results }) =
        (parse(sent)?, parse(received)?)
    else {
        return Err(invalid());
    };
    let mut keys = HashSet::with_capacity(objects.len());
    for item in objects {
        if !keys.insert(item.key) {
            return Err(invalid());
        }
    }
    for outcome in results {
        let (Outcome::Deleted(item) | Outcome::Error(item)) = outcome;
        if !keys.remove(&item.key) {
            return Err(invalid());
        }
    }
    if !keys.is_empty() {
        return Err(invalid());
    }
    Ok(())
}

#[async_trait::async_trait]
impl HttpService for Checked {
    async fn call(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        let deleting = req.method() == "POST"
            && req.uri().query().is_some_and(|query| {
                query
                    .split('&')
                    .any(|flag| matches!(flag, "delete" | "delete="))
            });
        if !deleting {
            return self.0.execute(req).await;
        }
        let sent = req.body().as_bytes().ok_or_else(invalid)?.clone();
        let response = self.0.execute(req).await?;
        if !response.status().is_success() {
            return Ok(response);
        }
        let (parts, body) = response.into_parts();
        let mut stream = body.bytes_stream();
        let mut received = Vec::new();
        while let Some(next) = stream.next().await {
            let bytes = next?;
            if received.len().saturating_add(bytes.len()) > 2 * 1024 * 1024 {
                return Err(invalid());
            }
            received.extend_from_slice(&bytes);
        }
        verify(&sent, &received)?;
        Ok(HttpResponse::from_parts(parts, received.into()))
    }
}
