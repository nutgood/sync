//! First-party Drive sign-in. The app keeps the secret binding in memory.
//! Neither the native URL handler nor a browser redirect receives a Drive grant.
use crate::{Error, Result, message};
use reqwest::{Client, Method, StatusCode, redirect};
use ring::pbkdf2;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    num::NonZeroU32,
    time::{Duration, Instant},
};
use url::{Host, Url};
use zeroize::Zeroizing;

#[cfg(target_os = "ios")]
const CALLBACK: &str = "org.fsync.drive.ios://login/callback";
#[cfg(target_os = "ios")]
const NATIVE_STATE: &str = "drive-ios-v1.";
#[cfg(not(target_os = "ios"))]
const CALLBACK: &str = "org.fsync.drive.mac://login/callback";
#[cfg(not(target_os = "ios"))]
const NATIVE_STATE: &str = "drive-mac-v1.";
const INVALID: &str = "Enter a Drive address such as https://drive.example.org.";
const WRONG: &str = "This sign-in doesn’t match this device. Start again from the Drive app.";

fn parse(s: &str) -> Result<Url> {
    let url = Url::parse(s).map_err(|_| message(INVALID))?;
    let local = match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if !(url.scheme() == "https" || (url.scheme() == "http" && local))
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(message(INVALID));
    }
    Ok(url)
}
pub fn origin(s: &str) -> Result<String> {
    let s = s.trim();
    if s.is_empty() {
        return Err(message(INVALID));
    }
    let u = parse(&if s.contains("://") {
        s.into()
    } else {
        format!("https://{s}")
    })?;
    if u.path() != "/" || u.query().is_some() {
        return Err(message(INVALID));
    }
    Ok(u.origin().ascii_serialization())
}
fn http() -> Result<Client> {
    Client::builder()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(35))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| Error::Network)
}
async fn read(mut r: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    if r.status() != StatusCode::OK {
        return Err(match r.status() {
            StatusCode::UNAUTHORIZED => {
                message("Sign-in failed. Check your account details and try again.")
            }
            StatusCode::FORBIDDEN => Error::Refused,
            StatusCode::UNPROCESSABLE_ENTITY => Error::Unsupported,
            StatusCode::TOO_MANY_REQUESTS => {
                message("Too many sign-in attempts. Try again in a minute.")
            }
            StatusCode::NOT_FOUND => message("No Drive sign-in service was found at this address."),
            _ => Error::Network,
        });
    }
    let mut out = vec![];
    while let Some(part) = r.chunk().await.map_err(|_| Error::Network)? {
        if part.len() > max - out.len() {
            return Err(Error::InvalidResponse);
        }
        out.extend_from_slice(&part);
    }
    Ok(out)
}
async fn request<T: DeserializeOwned>(api: &str, path: &str, body: Option<Value>) -> Result<T> {
    let mut req = http()?.request(
        if body.is_some() {
            Method::POST
        } else {
            Method::GET
        },
        format!("{api}/v1/identity/{path}"),
    );
    if let Some(b) = body {
        req = req.json(&b);
    }
    let data = read(req.send().await.map_err(|_| Error::Network)?, 65536).await?;
    serde_json::from_slice(&data).map_err(|_| Error::InvalidResponse)
}

#[derive(Deserialize)]
struct Config {
    local: bool,
    oidc: Option<Provider>,
    salt: String,
}
#[derive(Deserialize)]
struct Provider {
    name: String,
    issuer: String,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Site {
    pub drive: String,
    pub api: String,
    pub local: bool,
    pub provider: Option<String>,
    pub issuer: Option<String>,
    pub salt: String,
}
impl Site {
    pub async fn discover(drive: &str, override_api: Option<&str>) -> Result<Self> {
        let drive = origin(drive)?;
        let api = if let Some(api) = override_api.filter(|x| !x.trim().is_empty()) {
            origin(api)?
        } else {
            let res = http()?
                .get(format!("{drive}/"))
                .send()
                .await
                .map_err(|_| Error::Network)?;
            let html = read(res, 256 * 1024).await?;
            let html = std::str::from_utf8(&html).map_err(|_| Error::InvalidResponse)?;
            // This is the same deployment setting consumed by the web worker.
            let api=html.split_once("name=\"sync-api\" content=\"")
                .and_then(|(_,v)|v.split_once('"').map(|(s,_)|s))
                .ok_or_else(||message("This address doesn’t serve Drive. Enter the web address or specify both addresses in Advanced."))?;
            if api.is_empty() {
                drive.clone()
            } else {
                origin(api)?
            }
        };
        if drive.starts_with("https:") && !api.starts_with("https:") {
            return Err(message(INVALID));
        }
        let cfg: Config = request(&api, "config", None).await?;
        if (!cfg.local && cfg.oidc.is_none()) || cfg.salt.is_empty() || cfg.salt.len() > 256 {
            return Err(Error::InvalidResponse);
        }
        if let Some(p) = &cfg.oidc {
            parse(&p.issuer)?;
        }
        Ok(Self {
            drive,
            api,
            local: cfg.local,
            provider: cfg.oidc.as_ref().map(|v| v.name.clone()),
            issuer: cfg.oidc.map(|v| v.issuer),
            salt: cfg.salt,
        })
    }

    pub async fn login(&self, user: &str, password: Zeroizing<String>) -> Result<Login> {
        if !self.local {
            return Err(message("Use single sign-on for this Drive."));
        }
        let user = user.trim().to_ascii_lowercase();
        if user.len() < 3
            || user.len() > 40
            || !user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            || password.is_empty()
        {
            return Err(message("Enter your Drive username and password."));
        }
        let salt = serde_json::to_vec(&["drive-v1", "login", &self.salt, &user, ""])?;
        let credential = tokio::task::spawn_blocking(move || derive(&password, &salt)).await?;
        let g: Grant = request(
            &self.api,
            "login",
            Some(json!({"username":user,"credential":*credential})),
        )
        .await?;
        g.login(user.clone(), user)
    }
    /// With `fresh`, the provider asks who is signing in. Otherwise one with
    /// an open session can return the account that Drive just refused.
    pub async fn start(&self, fresh: bool) -> Result<(String, Attempt)> {
        if self.issuer.is_none() {
            return Err(message("This Drive uses a username and password."));
        }
        #[derive(Deserialize)]
        struct Start {
            url: String,
            state: String,
            browser: String,
        }
        let begin = |body| request::<Start>(&self.api, "oidc/start", Some(body));
        let start = if fresh {
            match begin(json!({"fresh": true})).await {
                // An older Sync API does not know the field.
                Err(Error::Unsupported) => begin(json!({})).await?,
                result => result?,
            }
        } else {
            begin(json!({})).await?
        };
        let mut url = parse(&start.url)?;
        let value = |k: &str| {
            url.query_pairs()
                .filter(|(n, _)| n == k)
                .map(|(_, v)| v.into_owned())
                .collect::<Vec<_>>()
        };
        if start.state.is_empty()
            || start.state.len() > 1024
            || start.browser.len() != 64
            || (self.api.starts_with("https:") && url.scheme() != "https")
            || value("state") != [start.state.as_str()]
            || value("redirect_uri") != [format!("{}/drive/oidc/callback", self.drive)]
        {
            return Err(message(
                "The sign-in provider is not configured for this Drive address.",
            ));
        }
        // Wrap the opaque server state so the callback page can distinguish
        // app requests from an expired web login. The entire value is
        // checked here on return. Only the original state is sent to Sync.
        let mut query: Vec<_> = url
            .query_pairs()
            .map(|(k, v)| {
                let value = if k == "state" {
                    format!("{NATIVE_STATE}{v}")
                } else {
                    v.into_owned()
                };
                (k.into_owned(), value)
            })
            .collect();
        if fresh && !query.iter().any(|(k, _)| k == "prompt") {
            query.push(("prompt".into(), "login".into()));
        }
        url.query_pairs_mut().clear().extend_pairs(query);
        Ok((
            url.into(),
            Attempt {
                state: start.state,
                binding: Zeroizing::new(start.browser),
                created: Instant::now(),
            },
        ))
    }
    pub async fn logout(&self, token: Zeroizing<String>) {
        if let Ok(c) = http() {
            let _ = c
                .post(format!("{}/v1/identity/logout", self.api))
                .json(&json!({"token":*token}))
                .timeout(Duration::from_secs(3))
                .send()
                .await;
        }
    }
}
pub struct Login {
    pub identity: String,
    pub name: String,
    pub token: String,
    pub lifetime: u64,
    pub unverified: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Grant {
    token: String,
    lifetime: u64,
    username: Option<String>,
    replica: Option<String>,
    #[serde(default)]
    email_unverified: bool,
}
impl Grant {
    fn login(self, identity: String, name: String) -> Result<Login> {
        if self.token.len() != 64 || self.lifetime < 5000 || identity.is_empty() || name.is_empty()
        {
            return Err(Error::InvalidResponse);
        }
        Ok(Login {
            identity,
            name,
            token: self.token,
            lifetime: self.lifetime,
            unverified: self.email_unverified,
        })
    }
}
fn derive(password: &str, salt: &[u8]) -> Zeroizing<String> {
    let mut out = Zeroizing::new([0u8; 32]);
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(600000).unwrap(),
        salt,
        password.as_bytes(),
        &mut *out,
    );
    Zeroizing::new(hex::encode(out.as_slice()))
}
pub struct Attempt {
    state: String,
    binding: Zeroizing<String>,
    created: Instant,
}
impl Attempt {
    fn reply(&self, callback: &str, issuer: &str) -> Result<Value> {
        let err = || message(WRONG);
        if self.created.elapsed() >= Duration::from_secs(300)
            || callback.len() > 16384
            || callback.split_once('?').map(|v| v.0) != Some(CALLBACK)
        {
            return Err(err());
        }
        let url = Url::parse(callback).map_err(|_| err())?;
        if url.fragment().is_some() {
            return Err(err());
        }
        let mut query = std::collections::BTreeMap::new();
        for (name, value) in url.query_pairs() {
            if !matches!(name.as_ref(), "state" | "iss" | "code")
                || query.insert(name, value).is_some()
            {
                return Err(err());
            }
        }
        if query
            .get("state")
            .and_then(|s| s.strip_prefix(NATIVE_STATE))
            != Some(&self.state)
            || query.get("code").is_none_or(|v| v.is_empty())
            || query.get("iss").is_some_and(|v| v != issuer)
        {
            return Err(err());
        }
        Ok(
            json!({"code":query["code"],"state":self.state,"browser":*self.binding,"iss":query.get("iss")}),
        )
    }
    pub async fn complete(self, site: &Site, callback: &str) -> Result<Login> {
        let reply = self.reply(
            callback,
            site.issuer.as_deref().ok_or_else(|| message(WRONG))?,
        )?;
        let g: Grant = request(&site.api, "oidc/finish", Some(reply)).await?;
        let id = g.replica.clone().ok_or(Error::InvalidResponse)?;
        let name = g.username.clone().ok_or(Error::InvalidResponse)?;
        g.login(id, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_origins() {
        assert_eq!(
            origin(" drive.example.org/ ").unwrap(),
            "https://drive.example.org"
        );
        assert_eq!(origin("http://[::1]:8080/").unwrap(), "http://[::1]:8080");
        for bad in [
            "file:///tmp/a",
            "http://192.168.1.2",
            "https://a:b@example.org",
            "https://example.org/a",
            "https://example.org?url=a",
            "https://example.org#test",
            "https://",
        ] {
            assert!(origin(bad).is_err(), "{bad}");
        }
    }
    #[test]
    fn only_this_session_can_continue() {
        let a = Attempt {
            binding: Zeroizing::new("local-binding".into()),
            state: "s".into(),
            created: Instant::now(),
        };
        let valid =
            format!("{CALLBACK}?code=hello%2Bworld&state={NATIVE_STATE}s&iss=https%3A%2F%2Ftest");
        assert_eq!(
            a.reply(&valid, "https://test").unwrap()["code"],
            "hello+world"
        );
        for extra in [
            "&code=x",
            "&state=x",
            "#bad",
            "&browser=override",
            "&url=redirect",
        ] {
            assert!(a.reply(&format!("{valid}{extra}"), "https://test").is_err());
        }
        assert!(a.reply(&valid, "https://wrong").is_err());
        assert!(
            a.reply(&valid.replace(NATIVE_STATE, ""), "https://test")
                .is_err()
        );
        assert!(
            a.reply(&valid.replace("v1.s", "v1.wrong"), "https://test")
                .is_err()
        );
    }
}

#[cfg(test)]
#[path = "interop.rs"]
mod interop;
