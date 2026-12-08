//! Google OAuth 2.0 for native desktop apps (RFC 8252 loopback redirect + RFC 7636 PKCE).

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::crypto::{base64url_no_pad, percent_encode, query_decode, random_bytes, sha256};
use super::json::{self, JsonValue};

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive.readonly";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

/// Google Cloud Desktop OAuth client credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthClient {
    pub client_id: String,
    /// Google Desktop OAuth clients still include a client_secret alongside PKCE.
    pub client_secret: String,
}

impl OAuthClient {
    /// Parses either Google's downloaded `credentials.json` (`{"installed": {...}}` or
    /// `{"web": {...}}`), a flat JSON object with `client_id`, or `client_id` optionally
    /// followed by whitespace / newline / colon-less pair `client_id client_secret`.
    pub fn parse_input(raw: &str) -> Result<OAuthClient, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Paste your Google OAuth credentials.json or Client ID first.".into());
        }
        if trimmed.starts_with('{') {
            return parse_credentials_json(trimmed);
        }
        // Accept `client_id` alone or `client_id` + `client_secret` separated by whitespace/comma.
        let parts: Vec<&str> = trimmed
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .collect();
        match parts.as_slice() {
            [id] => validate_client(id, ""),
            [id, secret] => validate_client(id, secret),
            _ => Err(
                "Enter a Client ID (and optional Client Secret), or paste Google's credentials.json."
                    .into(),
            ),
        }
    }
}

fn validate_client(id: &str, secret: &str) -> Result<OAuthClient, String> {
    let id = id.trim();
    let secret = secret.trim();
    if id.is_empty() || id.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("That Client ID isn't valid.".into());
    }
    if secret.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("That Client Secret isn't valid.".into());
    }
    Ok(OAuthClient {
        client_id: id.to_owned(),
        client_secret: secret.to_owned(),
    })
}

pub fn parse_credentials_json(text: &str) -> Result<OAuthClient, String> {
    let root = json::parse(text).map_err(|_| "That doesn't look like valid JSON.".to_owned())?;
    let obj = root
        .get("installed")
        .or_else(|| root.get("web"))
        .unwrap_or(&root);
    let client_id = obj
        .get_str("client_id")
        .ok_or("No \"client_id\" found in credentials JSON.")?;
    let client_secret = obj.get_str("client_secret").unwrap_or("");
    validate_client(client_id, client_secret)
}

/// Access/refresh token pair returned by Google's token endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Unix epoch seconds when `access_token` expires.
    pub expires_at: u64,
}

/// Starts a loopback OAuth listener, returns the browser auth URL and a handle that waits
/// for Google's redirect and exchanges the code for tokens.
pub struct PendingAuth {
    pub auth_url: String,
    listener: TcpListener,
    redirect_uri: String,
    verifier: String,
    state: String,
    client: OAuthClient,
}

impl PendingAuth {
    pub fn start(client: OAuthClient) -> Result<PendingAuth, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|e| format!("cannot start local sign-in listener: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("cannot read local sign-in port: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("cannot configure sign-in listener: {e}"))?;

        let verifier = base64url_no_pad(
            &random_bytes(48).map_err(|e| format!("cannot generate PKCE verifier: {e}"))?,
        );
        let challenge = base64url_no_pad(&sha256(verifier.as_bytes()));
        let state = base64url_no_pad(
            &random_bytes(24).map_err(|e| format!("cannot generate OAuth state: {e}"))?,
        );
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");
        let auth_url = build_auth_url(&client.client_id, &redirect_uri, &challenge, &state);
        Ok(PendingAuth {
            auth_url,
            listener,
            redirect_uri,
            verifier,
            state,
            client,
        })
    }

    /// Blocks (polling `cancel`) until Google redirects back to `127.0.0.1`, then exchanges
    /// the authorization code for access and refresh tokens.
    pub fn wait_and_exchange(self, cancel: &Arc<AtomicBool>) -> Result<TokenResponse, String> {
        let code = wait_for_callback(&self.listener, &self.state, cancel, CALLBACK_TIMEOUT)?;
        exchange_code(
            TOKEN_URL,
            &self.client,
            &code,
            &self.redirect_uri,
            &self.verifier,
        )
    }
}

pub fn build_auth_url(
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
) -> String {
    format!(
        "{AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&code_challenge={}&code_challenge_method=S256&state={}",
        percent_encode(client_id),
        percent_encode(redirect_uri),
        percent_encode(DRIVE_SCOPE),
        percent_encode(code_challenge),
        percent_encode(state),
    )
}

fn wait_for_callback(
    listener: &TcpListener,
    expected_state: &str,
    cancel: &Arc<AtomicBool>,
    timeout: Duration,
) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Relaxed) {
            return Err("Sign-in was cancelled.".into());
        }
        if Instant::now() >= deadline {
            return Err("Timed out waiting for Google sign-in.".into());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                match handle_callback_connection(&mut stream, expected_state) {
                    CallbackOutcome::Code(code) => return Ok(code),
                    CallbackOutcome::Error(msg) => return Err(msg),
                    CallbackOutcome::Ignore => continue, // e.g. browser /favicon.ico probe
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("sign-in callback failed: {e}")),
        }
    }
}

enum CallbackOutcome {
    Code(String),
    Error(String),
    Ignore,
}

fn handle_callback_connection(stream: &mut TcpStream, expected_state: &str) -> CallbackOutcome {
    _ = stream.set_nonblocking(false);
    _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut buf = [0u8; 8192];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return CallbackOutcome::Ignore,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let Some(first_line) = req.lines().next() else {
        return CallbackOutcome::Ignore;
    };
    let Some(target) = first_line.split_whitespace().nth(1) else {
        return CallbackOutcome::Ignore;
    };
    if !target.starts_with("/callback") {
        let _ = write!(
            stream,
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return CallbackOutcome::Ignore;
    }
    match parse_callback_query(target, expected_state) {
        Ok(code) => {
            send_html(
                stream,
                "200 OK",
                "Signed in to wushang",
                "Google Drive is connected. You can close this tab and return to wushang.",
            );
            CallbackOutcome::Code(code)
        }
        Err(msg) => {
            send_html(stream, "400 Bad Request", "Sign-in failed", &msg);
            CallbackOutcome::Error(msg)
        }
    }
}

fn send_html(stream: &mut TcpStream, status: &str, heading: &str, detail: &str) {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{heading}</title>\
         <style>body{{font-family:-apple-system,system-ui,sans-serif;background:#141414;color:#eee;\
         display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;}}\
         .card{{background:#1e1e1e;border:1px solid #2e2e2e;border-radius:12px;padding:32px 36px;\
         max-width:440px;text-align:center;}}h1{{font-size:20px;margin:0 0 10px;}}\
         p{{color:#aaa;font-size:14px;line-height:1.5;margin:0;}}</style></head>\
         <body><div class=\"card\"><h1>{heading}</h1><p>{detail}</p></div></body></html>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

pub fn parse_callback_query(target: &str, expected_state: &str) -> Result<String, String> {
    let query = target.split_once('?').map_or("", |(_, q)| q);
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "code" => code = Some(query_decode(v)),
                "state" => state = Some(query_decode(v)),
                "error" => error = Some(query_decode(v)),
                _ => {}
            }
        }
    }
    if let Some(err) = error {
        return Err(if err == "access_denied" {
            "Google sign-in was denied.".into()
        } else {
            format!("Google sign-in error: {err}")
        });
    }
    if state.as_deref() != Some(expected_state) {
        return Err("Sign-in state mismatch. Please try again.".into());
    }
    code.filter(|c| !c.is_empty())
        .ok_or_else(|| "Google did not return an authorization code.".into())
}

fn oauth_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(concat!("wushang/", env!("CARGO_PKG_VERSION")))
        .http_status_as_error(false)
        .timeout_global(Some(HTTP_TIMEOUT))
        .build()
        .into()
}

pub fn exchange_code(
    token_url: &str,
    client: &OAuthClient,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<TokenResponse, String> {
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", &client.client_id),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
    ];
    if !client.client_secret.is_empty() {
        form.push(("client_secret", &client.client_secret));
    }
    post_token_form(token_url, &form)
}

pub fn refresh_access_token(
    client: &OAuthClient,
    refresh_token: &str,
) -> Result<TokenResponse, String> {
    refresh_access_token_at(TOKEN_URL, client, refresh_token)
}

pub fn refresh_access_token_at(
    token_url: &str,
    client: &OAuthClient,
    refresh_token: &str,
) -> Result<TokenResponse, String> {
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", &client.client_id),
    ];
    if !client.client_secret.is_empty() {
        form.push(("client_secret", &client.client_secret));
    }
    post_token_form(token_url, &form)
}

fn post_token_form(token_url: &str, form: &[(&str, &str)]) -> Result<TokenResponse, String> {
    let mut response = oauth_agent()
        .post(token_url)
        .send_form(form.iter().copied())
        .map_err(|e| format!("cannot reach Google OAuth: {e}"))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(1 << 20)
        .read_to_string()
        .map_err(|e| format!("cannot read OAuth response: {e}"))?;
    let parsed = json::parse(&body).map_err(|_| format!("Google OAuth returned HTTP {status}"))?;
    if status != 200 {
        let desc = parsed
            .get_str("error_description")
            .or_else(|| parsed.get_str("error"))
            .unwrap_or("token exchange failed");
        return Err(format!("Google OAuth error ({status}): {desc}"));
    }
    parse_token_json(&parsed)
}

pub fn parse_token_json(v: &JsonValue) -> Result<TokenResponse, String> {
    let access_token = v
        .get_str("access_token")
        .filter(|s| !s.is_empty())
        .ok_or("Google OAuth response missing access_token")?
        .to_owned();
    let refresh_token = v
        .get_str("refresh_token")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let expires_in = v.get("expires_in").and_then(JsonValue::as_u64).unwrap_or(3600);
    let now = now_unix();
    Ok(TokenResponse {
        access_token,
        refresh_token,
        expires_at: now.saturating_add(expires_in),
    })
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_google_installed_and_plain_client_inputs() {
        let google_json = r#"{
            "installed": {
                "client_id": "12345.apps.googleusercontent.com",
                "project_id": "demo",
                "client_secret": "GOCSPX-secret123",
                "redirect_uris": ["http://localhost"]
            }
        }"#;
        let c = OAuthClient::parse_input(google_json).unwrap();
        assert_eq!(c.client_id, "12345.apps.googleusercontent.com");
        assert_eq!(c.client_secret, "GOCSPX-secret123");

        let pair = OAuthClient::parse_input("id-abc.apps.googleusercontent.com\nsecret-xyz").unwrap();
        assert_eq!(pair.client_id, "id-abc.apps.googleusercontent.com");
        assert_eq!(pair.client_secret, "secret-xyz");

        let id_only = OAuthClient::parse_input("id-only.apps.googleusercontent.com").unwrap();
        assert_eq!(id_only.client_id, "id-only.apps.googleusercontent.com");
        assert_eq!(id_only.client_secret, "");

        assert!(OAuthClient::parse_input("").is_err());
        assert!(OAuthClient::parse_input("{bad json").is_err());
    }

    #[test]
    fn callback_query_validates_state_and_errors() {
        assert_eq!(
            parse_callback_query("/callback?state=abc123&code=4%2F0AXcode", "abc123").unwrap(),
            "4/0AXcode"
        );
        assert!(parse_callback_query("/callback?state=wrong&code=abc", "abc123").is_err());
        assert!(parse_callback_query("/callback?error=access_denied", "abc123").is_err());
        assert!(parse_callback_query("/callback?state=abc123", "abc123").is_err());
    }

    #[test]
    fn loopback_listener_handles_favicon_then_valid_callback() {
        let client = OAuthClient {
            client_id: "cid".into(),
            client_secret: "csec".into(),
        };
        let pending = PendingAuth::start(client).unwrap();
        let addr = pending.listener.local_addr().unwrap();
        let state = pending.state.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let handle = std::thread::spawn(move || {
            wait_for_callback(&pending.listener, &state, &cancel_bg, Duration::from_secs(5))
        });

        // Browser favicon request is ignored, then real callback succeeds.
        let mut fav = TcpStream::connect(addr).unwrap();
        fav.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        drop(fav);

        let mut cb = TcpStream::connect(addr).unwrap();
        let req = format!(
            "GET /callback?state={}&code=hello_code HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            pending.auth_url.split("state=").nth(1).unwrap()
        );
        cb.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        _ = cb.read_to_string(&mut resp);
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(handle.join().unwrap().unwrap(), "hello_code");
    }

    #[test]
    fn loopback_listener_honors_cancellation() {
        let client = OAuthClient {
            client_id: "cid".into(),
            client_secret: "csec".into(),
        };
        let pending = PendingAuth::start(client).unwrap();
        let state = pending.state.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let handle = std::thread::spawn(move || {
            wait_for_callback(&pending.listener, &state, &cancel_bg, Duration::from_secs(10))
        });
        std::thread::sleep(Duration::from_millis(30));
        cancel.store(true, Relaxed);
        let err = handle.join().unwrap().unwrap_err();
        assert!(err.contains("cancelled"));
    }
}
