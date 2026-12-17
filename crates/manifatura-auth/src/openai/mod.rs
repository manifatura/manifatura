//! OpenAI's Sign in with ChatGPT: the user signs in through the browser and approves
//! plan usage, and the model calls of your agent run on their ChatGPT plan.
//!
//! This follows OpenAI's flow for open-source and locally run apps: the app registers itself
//! on the first sign-in (no client secret, no API key), the browser returns to a loopback
//! callback on `127.0.0.1`, and requests go to the public Responses API.
//!
//! ```no_run
//! # async fn demo() -> Result<(), manifatura_auth::openai::Error> {
//! use manifatura_auth::openai::SignIn;
//!
//! let sign_in = SignIn::new("my-app", SignIn::default_path("my-app"));
//! if sign_in.account().is_none() {
//!     let login = sign_in.login().await?;
//!     println!("Open {}", login.url()); // or open the browser for the user
//!     let account = login.finish().await?;
//!     println!("Signed in as {:?}", account.email);
//! }
//! let models = sign_in.models().await?;
//! let provider = sign_in.provider(); // a manifatura Provider
//! # let _ = (models, provider);
//! # Ok(()) }
//! ```
//!
//! Tokens live in one owner-only JSON file per app ([`SignIn::default_path`]). Refreshes are
//! serialised across processes with a lock file beside it, since a refresh token rotates.
//!
//! Show the user "Using ChatGPT plan" near the composer and link "Manage usage" to
//! [`USAGE_URL`], as OpenAI's guidelines ask.

mod oauth;
mod store;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use manifatura_core::{Effort, ErrorKind, ProviderError};
use manifatura_providers::responses::{BearerFuture, Credentials, Responses};
use serde::Serialize;
use serde_json::Value;
use tokio::net::TcpListener;

use store::{Saved, Session, Store};

/// OpenAI's OAuth issuer.
pub const ISSUER: &str = "https://auth.openai.com";
/// The API the tokens are for, and where requests go.
pub const API_BASE: &str = "https://api.openai.com/v1";
/// Where the user manages their plan usage.
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
/// The scope that allows requests on the user's plan.
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
/// Refresh this long before the access token expires.
const REFRESH_MARGIN: u64 = 300;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(600);

/// A sign-in or token failure.
#[derive(Clone, Debug)]
pub struct Error(String);

impl Error {
    fn new(m: impl Into<String>) -> Self {
        Self(m.into())
    }
    fn io(e: std::io::Error) -> Self {
        Self(e.to_string())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

pub(crate) fn client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let _ = rustls::crypto::ring::default_provider().install_default();
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(60))
                .build()
                .expect("HTTP client")
        })
        .clone()
}

/// Who is signed in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Account {
    /// The account's email, if the ID token had one.
    pub email: Option<String>,
    /// The verified subject of the ID token.
    pub subject: String,
    /// Whether the user allowed this app to use their ChatGPT plan.
    pub plan_usage: bool,
}

/// A model the account can use, with what the plan's catalog says of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Model {
    /// The id to request, e.g. as `Agent::model`.
    pub slug: String,
    /// A name to show people.
    pub display_name: String,
    /// Its context window in tokens, when the catalog gives one.
    pub context_window: Option<u32>,
    /// The reasoning effort it uses when none is asked for.
    pub default_effort: Option<Effort>,
    /// The efforts it accepts, from the least, each with the catalog's description.
    pub efforts: Vec<(Effort, String)>,
}

impl Model {
    /// A model known only by its id, for tests and apps that list models of their own; set the
    /// catalog's fields after.
    pub fn new(slug: impl Into<String>) -> Self {
        let slug = slug.into();
        Self {
            display_name: slug.clone(),
            slug,
            context_window: None,
            default_effort: None,
            efforts: Vec::new(),
        }
    }
}

/// Lists the inventory visible to an OpenAI API key. An ID being listed does not imply
/// that it supports Responses or tool calls.
pub async fn api_models(key: &str) -> Result<Vec<String>, Error> {
    api_model_ids(API_BASE, key).await
}

async fn api_model_ids(base: &str, key: &str) -> Result<Vec<String>, Error> {
    let inventory = model_inventory(base, key).await?;
    let data = inventory["data"]
        .as_array()
        .ok_or_else(|| Error::new("model inventory is missing data"))?;
    let mut models = data
        .iter()
        .map(|item| {
            item["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| Error::new("model inventory contains an entry without an id"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    models.sort_unstable();
    Ok(models)
}

async fn model_inventory(base: &str, bearer: &str) -> Result<Value, Error> {
    let response = client()
        .get(format!("{base}/models"))
        .bearer_auth(bearer)
        .send()
        .await
        .map_err(|e| Error::new(format!("listing models: {}", e.without_url())))?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::new(format!("listing models failed (HTTP {status})")));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| Error::new(e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| Error::new(format!("reading model inventory: {e}")))
}

/// Sign in with ChatGPT for one app. Cheap to clone.
#[derive(Clone, Debug)]
pub struct SignIn {
    inner: Arc<Inner>,
}

struct Inner {
    app: String,
    store: Store,
    issuer: String,
    api: String,
    /// The access token handed out last, to tell a refused token from one another process
    /// already replaced.
    last: Mutex<Option<String>>,
    refreshing: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let has_token = self.last.lock().map(|g| g.is_some()).unwrap_or(false);
        f.debug_struct("Inner")
            .field("app", &self.app)
            .field("store", &self.store)
            .field("issuer", &self.issuer)
            .field("api", &self.api)
            .field("last", &if has_token { "[redacted]" } else { "None" })
            .finish_non_exhaustive()
    }
}

impl SignIn {
    /// Sign-in for `app` (its name, shown to the user when it first registers), with its
    /// credentials at `path`.
    pub fn new(app: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self::with_endpoints(app, path, ISSUER, API_BASE)
    }

    /// Like [`new`](Self::new), with another issuer and API (tests).
    pub fn with_endpoints(
        app: impl Into<String>,
        path: impl Into<PathBuf>,
        issuer: impl Into<String>,
        api: impl Into<String>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                app: app.into(),
                store: Store::new(path.into()),
                issuer: issuer.into().trim_end_matches('/').to_string(),
                api: api.into().trim_end_matches('/').to_string(),
                last: Mutex::new(None),
                refreshing: tokio::sync::Mutex::new(()),
            }),
        }
    }

    /// `$XDG_CONFIG_HOME/manifatura/chatgpt/<app>.json` (`~/.config/…` without it).
    pub fn default_path(app: &str) -> PathBuf {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()))
                    .join(".config")
            });
        config
            .join("manifatura/chatgpt")
            .join(format!("{app}.json"))
    }

    /// The credential file.
    pub fn path(&self) -> &Path {
        self.inner.store.path()
    }

    /// The signed-in account, if any.
    pub fn account(&self) -> Option<Account> {
        let s = self.inner.store.read().ok()??.session?;
        Some(account_of(&s))
    }

    /// Starts a sign-in: listens on a loopback port and builds the URL to open in the
    /// browser. Finish it with [`Login::finish`].
    pub async fn login(&self) -> Result<Login, Error> {
        let saved = self.inner.store.load().map_err(Error::io)?;
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(Error::io)?;
        let port = listener.local_addr().map_err(Error::io)?.port();
        let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");
        let pkce = oauth::pkce();
        let state = oauth::random_token();
        let nonce = oauth::random_token();
        let resource = self.inner.api.clone();
        let mut params: Vec<(&str, String)> = vec![
            ("response_type", "code".into()),
            (
                "client_id",
                saved
                    .client_id
                    .clone()
                    .unwrap_or_else(|| DYNAMIC_CLIENT.into()),
            ),
            ("redirect_uri", redirect_uri.clone()),
            ("scope", SCOPES.into()),
            ("resource", resource),
            ("state", state.clone()),
            ("nonce", nonce.clone()),
            ("code_challenge", pkce.challenge.clone()),
            ("code_challenge_method", "S256".into()),
            ("ext_agent_host_id", saved.host_id.clone()),
        ];
        match (&saved.client_id, &saved.session) {
            (None, _) => params.push(("agent_name_hint", self.inner.app.clone())),
            (Some(_), Some(s)) => {
                params.push(("id_token_hint", s.id_token.clone()));
                if let Some(e) = &s.email {
                    params.push(("login_hint", e.clone()));
                }
            }
            (Some(_), None) => {}
        }
        let url = url::Url::parse_with_params(
            &format!("{}/api/accounts/authorize", self.inner.issuer),
            &params,
        )
        .map_err(|e| Error::new(e.to_string()))?;
        let (paste, pasted) = tokio::sync::mpsc::unbounded_channel();
        Ok(Login {
            sign_in: self.clone(),
            url: url.to_string(),
            listener,
            paste,
            pasted,
            state,
            nonce,
            verifier: pkce.verifier,
            redirect_uri,
            client_id: saved.client_id,
        })
    }

    /// Signs out: revokes the session and forgets its tokens. With `forget_registration`,
    /// also forgets this app's registration, so the next sign-in may pick another account.
    pub async fn logout(&self, forget_registration: bool) -> Result<(), Error> {
        let _g = self.inner.refreshing.lock().await;
        let _lock = self.inner.store.lock().await.map_err(Error::io)?;
        let Some(mut saved) = self.inner.store.read().map_err(Error::io)? else {
            return Ok(());
        };
        if let (Some(s), Some(cid)) = (&saved.session, &saved.client_id) {
            // Best effort: the tokens are forgotten either way.
            let _ = oauth::post_form(
                &format!("{}/api/accounts/oauth/revoke", self.inner.issuer),
                oauth::form(&[
                    ("token", &s.refresh_token),
                    ("token_type_hint", "refresh_token"),
                    ("client_id", cid),
                ]),
            )
            .await;
        }
        saved.session = None;
        if forget_registration {
            saved.client_id = None;
        }
        self.inner.store.write(&saved).map_err(Error::io)?;
        *self.inner.last.lock().unwrap() = None;
        Ok(())
    }

    /// The models the account can use, in the order the API lists them.
    pub async fn models(&self) -> Result<Vec<Model>, Error> {
        let token = self
            .access(false)
            .await
            .map_err(|e| Error::new(e.message))?;
        let v = model_inventory(&self.inner.api, &token).await?;
        let mut out = Vec::new();
        for m in v["models"].as_array().into_iter().flatten() {
            if m["visibility"] == "list"
                && let Some(slug) = m["slug"].as_str()
            {
                let efforts = m["supported_reasoning_levels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|l| {
                        let effort = Effort::parse(l["effort"].as_str()?)?;
                        Some((
                            effort,
                            l["description"].as_str().unwrap_or_default().to_string(),
                        ))
                    })
                    .collect();
                out.push(Model {
                    slug: slug.into(),
                    display_name: m["display_name"].as_str().unwrap_or(slug).into(),
                    context_window: m["context_window"]
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok()),
                    default_effort: m["default_reasoning_level"]
                        .as_str()
                        .and_then(Effort::parse),
                    efforts,
                });
            }
        }
        if out.is_empty() {
            for m in v["data"].as_array().into_iter().flatten() {
                if let Some(id) = m["id"].as_str() {
                    out.push(Model {
                        slug: id.into(),
                        display_name: id.into(),
                        context_window: None,
                        default_effort: None,
                        efforts: Vec::new(),
                    });
                }
            }
        }
        Ok(out)
    }

    /// A provider that runs requests on the user's plan: the Responses API with this sign-in's
    /// tokens, tools grouped in a namespace, and no `max_output_tokens` (the route rejects it).
    pub fn provider(&self) -> Responses {
        Responses::new(self.inner.api.clone())
            .credentials(self.clone())
            .namespace("workspace", "Tools for the user's workspace.")
            .max_output_tokens(false)
    }

    /// A valid access token, refreshed first when it is about to expire or was refused.
    async fn access(&self, refused: bool) -> Result<String, ProviderError> {
        let auth = |m: String| ProviderError::new(ErrorKind::Auth, m);
        let session = |saved: Option<Saved>| -> Result<(Saved, Session), ProviderError> {
            let saved = saved.ok_or_else(|| auth("not signed in to ChatGPT".into()))?;
            let s = saved
                .session
                .clone()
                .ok_or_else(|| auth("not signed in to ChatGPT".into()))?;
            if !s.plan_usage() {
                return Err(auth(
                    "ChatGPT plan usage was not allowed for this app; sign in again and allow it"
                        .into(),
                ));
            }
            Ok((saved, s))
        };
        let read = || self.inner.store.read().map_err(|e| auth(e.to_string()));
        let last = self.inner.last.lock().unwrap().clone();
        let usable = |s: &Session| {
            let fresh = s.expires_at > oauth::now() + REFRESH_MARGIN;
            // A refused token is usable only if someone already replaced it.
            fresh && (!refused || last.as_deref() != Some(s.access_token.as_str()))
        };
        let (_, s) = session(read()?)?;
        if usable(&s) {
            *self.inner.last.lock().unwrap() = Some(s.access_token.clone());
            return Ok(s.access_token);
        }
        let _g = self.inner.refreshing.lock().await;
        let _lock = self
            .inner
            .store
            .lock()
            .await
            .map_err(|e| auth(e.to_string()))?;
        let (mut saved, s) = session(read()?)?;
        if usable(&s) {
            *self.inner.last.lock().unwrap() = Some(s.access_token.clone());
            return Ok(s.access_token);
        }
        let client_id = saved
            .client_id
            .clone()
            .ok_or_else(|| auth("the ChatGPT registration is missing; sign in again".into()))?;
        let v = oauth::post_form(
            &format!("{}/api/accounts/oauth/token", self.inner.issuer),
            oauth::form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("refresh_token", &s.refresh_token),
                ("resource", &self.inner.api),
            ]),
        )
        .await
        .map_err(|(status, code, desc)| {
            if status == 0 {
                ProviderError::new(
                    ErrorKind::Network,
                    format!("refreshing the ChatGPT sign-in: {desc}"),
                )
            } else {
                auth(format!(
                    "the ChatGPT sign-in has ended ({code}); sign in again{}",
                    if desc.is_empty() {
                        String::new()
                    } else {
                        format!(": {desc}")
                    }
                ))
            }
        })?;
        let updated =
            tokens_into(&v, s).map_err(|e| auth(format!("refreshing the ChatGPT sign-in: {e}")))?;
        saved.session = Some(updated.clone());
        self.inner
            .store
            .write(&saved)
            .map_err(|e| auth(e.to_string()))?;
        *self.inner.last.lock().unwrap() = Some(updated.access_token.clone());
        Ok(updated.access_token)
    }
}

impl Credentials for SignIn {
    fn bearer(&self, refused: bool) -> BearerFuture<'_> {
        Box::pin(self.access(refused))
    }
}

fn account_of(s: &Session) -> Account {
    Account {
        email: s.email.clone(),
        subject: s.subject.clone(),
        plan_usage: s.plan_usage(),
    }
}

/// Applies a token response to a session (a refresh may leave out the ID token and scope).
fn tokens_into(v: &Value, mut s: Session) -> Result<Session, Error> {
    let access = v["access_token"]
        .as_str()
        .ok_or_else(|| Error::new("the response has no access token"))?;
    s.access_token = access.into();
    if let Some(r) = v["refresh_token"].as_str() {
        s.refresh_token = r.into();
    }
    if let Some(i) = v["id_token"].as_str() {
        s.id_token = i.into();
    }
    if let Some(t) = v["token_type"].as_str() {
        s.token_type = t.into();
    }
    if let Some(scope) = scopes(v) {
        s.scopes = scope;
    }
    let now = oauth::now();
    s.expires_at = now + v["expires_in"].as_u64().unwrap_or(3600);
    s.saved_at = now;
    Ok(s)
}

fn scopes(v: &Value) -> Option<Vec<String>> {
    match &v["scope"] {
        Value::String(s) => Some(s.split_whitespace().map(String::from).collect()),
        Value::Array(a) => Some(
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect(),
        ),
        _ => None,
    }
}

/// A sign-in in progress: open [`url`](Self::url) in the browser, then [`finish`](Self::finish).
/// When the browser runs on another machine and cannot reach this one, pass the address it ends
/// on to [`Paste::submit`] instead.
pub struct Login {
    sign_in: SignIn,
    url: String,
    listener: TcpListener,
    paste: tokio::sync::mpsc::UnboundedSender<Result<oauth::Callback, Error>>,
    pasted: tokio::sync::mpsc::UnboundedReceiver<Result<oauth::Callback, Error>>,
    state: String,
    nonce: String,
    verifier: String,
    redirect_uri: String,
    client_id: Option<String>,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("sign_in", &self.sign_in)
            .field("redirect_uri", &self.redirect_uri)
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

impl Login {
    /// The URL to open in the user's browser.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Where to hand in the URL the browser was sent to, when it cannot reach this machine.
    pub fn paste(&self) -> Paste {
        Paste {
            state: self.state.clone(),
            send: self.paste.clone(),
        }
    }

    /// Waits (up to 10 minutes) for the browser to come back, or for a pasted URL, exchanges
    /// the code, checks the ID token and saves the session.
    pub async fn finish(mut self) -> Result<Account, Error> {
        let back = tokio::time::timeout(LOGIN_TIMEOUT, async {
            tokio::select! {
                r = oauth::wait_callback(&self.listener, &self.state) => r.map(|(cb, sock)| (cb, Some(sock))),
                Some(r) = self.pasted.recv() => r.map(|cb| (cb, None)),
            }
        })
        .await
        .map_err(|_| Error::new("sign-in timed out"))?;
        let (cb, sock) = back?;
        let r = self.complete(cb).await;
        if let Some(mut sock) = sock {
            let page = match &r {
                Ok(a) if a.plan_usage => {
                    "Signed in. You can close this tab and return to your editor."
                }
                Ok(_) => {
                    "Signed in, but plan usage was not allowed. Return to your editor to try again."
                }
                Err(_) => "Sign-in failed. Return to your editor for details.",
            };
            let _ = oauth::respond(&mut sock, if r.is_ok() { 200 } else { 500 }, page).await;
        }
        r
    }

    async fn complete(&self, cb: oauth::Callback) -> Result<Account, Error> {
        let inner = &self.sign_in.inner;
        let client_id = match (&self.client_id, cb.client_id) {
            (None, Some(issued)) => issued,
            (None, None) => {
                return Err(Error::new(
                    "the registration did not complete (no client id came back); try again",
                ));
            }
            (Some(saved), Some(back)) if *saved != back => {
                return Err(Error::new("the sign-in came back for another client"));
            }
            (Some(saved), _) => saved.clone(),
        };
        let v = oauth::post_form(
            &format!("{}/api/accounts/oauth/token", inner.issuer),
            oauth::form(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &cb.code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", &self.redirect_uri),
                ("resource", &inner.api),
            ]),
        )
        .await
        .map_err(|(status, code, desc)| {
            Error::new(format!("signing in failed (HTTP {status}, {code}): {desc}"))
        })?;
        let id_token = v["id_token"]
            .as_str()
            .ok_or_else(|| Error::new("the sign-in response has no ID token"))?;
        let claims = oauth::verify_id_token(
            id_token,
            &format!("{}/.well-known/jwks.json", inner.issuer),
            &inner.issuer,
            &client_id,
            &self.nonce,
        )
        .await?;
        let mut session = Session {
            issuer: inner.issuer.clone(),
            subject: claims["sub"].as_str().unwrap_or_default().into(),
            email: claims["email"].as_str().map(String::from),
            id_token: id_token.into(),
            access_token: String::new(),
            refresh_token: String::new(),
            token_type: "Bearer".into(),
            expires_at: 0,
            scopes: cb
                .scope
                .map(|s| s.split_whitespace().map(String::from).collect())
                .unwrap_or_default(),
            saved_at: 0,
        };
        session = tokens_into(&v, session)?;
        if session.refresh_token.is_empty() {
            return Err(Error::new("the sign-in response has no refresh token"));
        }
        let _lock = inner.store.lock().await.map_err(Error::io)?;
        let mut saved = inner.store.load().map_err(Error::io)?;
        saved.client_id = Some(client_id);
        saved.session = Some(session.clone());
        inner.store.write(&saved).map_err(Error::io)?;
        *inner.last.lock().unwrap() = None;
        Ok(account_of(&session))
    }
}

/// Hands a sign-in the URL the browser was sent to, from [`Login::paste`]. Clone it freely.
#[derive(Clone, Debug)]
pub struct Paste {
    state: String,
    send: tokio::sync::mpsc::UnboundedSender<Result<oauth::Callback, Error>>,
}

impl Paste {
    /// Finishes the sign-in with `url`, the address the browser ended on (it starts
    /// `http://127.0.0.1:…/auth/callback?`). An error means it is not this sign-in's answer, so
    /// the user can paste again; a declined sign-in is passed on, and [`Login::finish`] returns it.
    pub fn submit(&self, url: &str) -> Result<(), Error> {
        let parsed = url::Url::parse(url.trim())
            .ok()
            .filter(|u| u.path() == "/auth/callback");
        let query = parsed.as_ref().and_then(|u| u.query()).ok_or_else(|| {
            Error::new("that is not the address the browser was sent to after signing in")
        })?;
        let outcome = match oauth::read_callback(query, &self.state) {
            oauth::Outcome::Code(cb) => Ok(cb),
            oauth::Outcome::Failed(e) => Err(e),
            oauth::Outcome::NotOurs(_) => {
                return Err(Error::new(
                    "that address is from another sign-in, or has no code",
                ));
            }
        };
        self.send
            .send(outcome)
            .map_err(|_| Error::new("the sign-in has already finished"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn api_key_lists_the_authenticated_inventory_including_unfamiliar_ids() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut socket).lines();
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                "GET /v1/models HTTP/1.1"
            );
            let mut headers = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
                headers.push(line.to_ascii_lowercase());
            }
            assert!(headers.contains(&"authorization: bearer dummy-key".to_owned()));
            let body = r#"{"data":[{"id":"new-model"},{"id":"ft:custom"},{"id":"gpt-5.1"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let ids = api_model_ids(&base, "dummy-key").await.unwrap();
        server.await.unwrap();
        assert_eq!(ids, ["ft:custom", "gpt-5.1", "new-model"]);
    }

    #[test]
    fn token_responses_update_the_session() {
        let s = Session {
            issuer: "i".into(),
            subject: "u".into(),
            email: None,
            id_token: "id0".into(),
            access_token: "a0".into(),
            refresh_token: "r0".into(),
            token_type: "Bearer".into(),
            expires_at: 0,
            scopes: vec![PLAN_SCOPE.into()],
            saved_at: 0,
        };
        let s = tokens_into(
            &json!({"access_token":"a1","refresh_token":"r1","expires_in":3600}),
            s,
        )
        .unwrap();
        assert_eq!(s.access_token, "a1");
        assert_eq!(s.refresh_token, "r1");
        assert_eq!(s.id_token, "id0");
        assert!(s.plan_usage());
        assert!(s.expires_at > oauth::now() + 3000);
        let s = tokens_into(&json!({"access_token":"a2","scope":"openid email"}), s).unwrap();
        assert!(!s.plan_usage());
    }

    #[test]
    fn debug_redacts_tokens_and_oauth_secrets() {
        let sign_in = SignIn::new("test-app", "/tmp/manifatura-auth-debug-test.json");
        *sign_in.inner.last.lock().unwrap() = Some("secret-bearer-token-123".into());
        let sign_in_dbg = format!("{sign_in:?}");
        assert!(!sign_in_dbg.contains("secret-bearer-token-123"));
        assert!(sign_in_dbg.contains("[redacted]"));

        let session = Session {
            issuer: "https://auth.example".into(),
            subject: "sub-1".into(),
            email: Some("a@example.com".into()),
            id_token: "secret-id-token".into(),
            access_token: "secret-access-token".into(),
            refresh_token: "secret-refresh-token".into(),
            token_type: "Bearer".into(),
            expires_at: 100,
            scopes: vec![],
            saved_at: 50,
        };
        let session_dbg = format!("{session:?}");
        assert!(!session_dbg.contains("secret-id-token"));
        assert!(!session_dbg.contains("secret-access-token"));
        assert!(!session_dbg.contains("secret-refresh-token"));
    }

    #[tokio::test]
    async fn login_debug_redacts_pkce_and_state() {
        let dir = std::env::temp_dir().join(format!("mf-auth-dbg-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("creds.json");
        let sign_in = SignIn::new("test-app", &path);
        let login = sign_in.login().await.unwrap();
        let dbg = format!("{login:?}");
        assert!(!dbg.contains(&login.verifier));
        assert!(!dbg.contains(&login.state));
        assert!(!dbg.contains(&login.nonce));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
