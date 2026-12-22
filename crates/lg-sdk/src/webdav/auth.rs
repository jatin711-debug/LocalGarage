//! Authenticate native DAV requests before the bridge uses its daemon credential.

use super::MOUNT_USER;
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use digest_auth::{AuthContext, AuthorizationHeader, Qop};
use std::{
    collections::VecDeque,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use subtle::ConstantTimeEq;

const REALM: &str = "LocalGarage mount";
const MAX_CHALLENGES: usize = 256;

struct Challenge {
    nonce: String,
    highest: u32,
    // One bit per accepted count. Native clients pipeline reads, so a
    // later count can reach us first without invalidating earlier requests.
    seen: u64,
}

impl Challenge {
    fn accept(&mut self, count: u32) -> bool {
        if count > self.highest {
            self.seen = self.seen.checked_shl(count - self.highest).unwrap_or(0);
            self.highest = count;
        }
        let Some(bit) = 1u64.checked_shl(self.highest - count) else {
            return false;
        };
        let unused = self.seen & bit == 0;
        self.seen |= bit;
        unused
    }
}

fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub(super) struct MountAuth {
    pub(super) password: String,
    basic: String,
    authority: String,
    localhost: String,
    challenges: Mutex<VecDeque<Challenge>>,
}

impl MountAuth {
    pub(super) fn new(addr: SocketAddr) -> io::Result<Self> {
        let password = random_hex()?;
        Ok(Self {
            basic: STANDARD.encode(format!("{MOUNT_USER}:{password}")),
            password,
            authority: addr.to_string(),
            localhost: format!("localhost:{}", addr.port()),
            challenges: Mutex::new(VecDeque::new()),
        })
    }

    fn accepts_host(&self, host: &str) -> bool {
        host.eq_ignore_ascii_case(&self.authority)
            || host.eq_ignore_ascii_case(&self.localhost)
            || self.authority.strip_suffix(":80").is_some_and(|addr| {
                host.eq_ignore_ascii_case(addr) || host.eq_ignore_ascii_case("localhost")
            })
    }

    fn accepts_digest(&self, params: &str, method: &str, target: &str) -> bool {
        let Ok(mut auth) = AuthorizationHeader::parse(params) else {
            return false;
        };
        if auth.username != MOUNT_USER
            || auth.realm != REALM
            || auth.uri != target
            || auth.qop != Some(Qop::AUTH)
            || auth.algorithm != Default::default()
            || auth.userhash
            || auth.nc == 0
        {
            return false;
        }
        let response = std::mem::take(&mut auth.response);
        let context = AuthContext::new_with_method(
            MOUNT_USER,
            self.password.as_str(),
            target,
            None::<&[u8]>,
            method.into(),
        );
        auth.digest(&context);
        if !bool::from(response.as_bytes().ct_eq(auth.response.as_bytes())) {
            return false;
        }
        self.challenges
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter_mut()
            .find(|c| c.nonce == auth.nonce)
            .is_some_and(|c| c.accept(auth.nc))
    }

    fn challenge(&self) -> Response {
        let Ok(nonce) = random_hex() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        // The Windows WebClient redirector supports Digest on HTTP loopback.
        let digest =
            format!(r#"Digest realm="{REALM}", nonce="{nonce}", algorithm=MD5, qop="auth""#);
        let Ok(digest) = HeaderValue::from_str(&digest) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        {
            let mut challenges = self
                .challenges
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if challenges.len() == MAX_CHALLENGES {
                challenges.pop_front();
            }
            challenges.push_back(Challenge {
                nonce,
                highest: 0,
                seen: 0,
            });
        }
        let mut response = StatusCode::UNAUTHORIZED.into_response();
        response
            .headers_mut()
            .append(header::WWW_AUTHENTICATE, digest);
        response.headers_mut().append(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"LocalGarage mount\""),
        );
        response
    }
}

pub(super) async fn authorize(
    State(auth): State<Arc<MountAuth>>,
    req: Request,
    next: Next,
) -> Response {
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let authority = req.uri().authority().map(|a| a.as_str());
    let host = hosts.next().map(|h| h.to_str().unwrap_or("")).or(authority);
    if hosts.next().is_some()
        || !host.is_some_and(|h| auth.accepts_host(h))
        || authority.is_some_and(|h| !auth.accepts_host(h))
    {
        return StatusCode::MISDIRECTED_REQUEST.into_response();
    }
    let credentials = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split_once(' '));
    let target = req.uri().path_and_query().map_or("/", |pq| pq.as_str());
    let allowed = match credentials {
        Some((scheme, params)) if scheme.eq_ignore_ascii_case("Basic") => {
            bool::from(params.as_bytes().ct_eq(auth.basic.as_bytes()))
        }
        Some((scheme, params)) if scheme.eq_ignore_ascii_case("Digest") => {
            auth.accepts_digest(params, req.method().as_str(), target)
        }
        _ => false,
    };
    if allowed {
        next.run(req).await
    } else {
        auth.challenge()
    }
}
