//! API tokens, and the guard that keeps the open management API off the
//! objects channels are made of.

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, Method},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};

use crate::api::AppError;
use crate::config::{Right, TokenConfig};
use crate::content::channel::Channels;

/// The configured tokens. Only their hashes are known here.
pub struct Tokens(Vec<Token>);

struct Token {
    hash: [u8; 32],
    config: TokenConfig,
}

impl Tokens {
    pub fn new(configured: &[TokenConfig]) -> anyhow::Result<Self> {
        let mut tokens = Vec::new();
        for config in configured {
            let hash: [u8; 32] = hex::decode(&config.sha256)
                .ok()
                .and_then(|h| h.try_into().ok())
                .ok_or_else(|| anyhow::anyhow!("token '{}': sha256 is not 64 hex digits", config.name))?;
            anyhow::ensure!(!config.name.is_empty(), "a token has no name");
            tokens.push(Token { hash, config: config.clone() });
        }
        Ok(Self(tokens))
    }

    /// The name of the token a request carries, when it holds `right` on
    /// `channel` for what is built from `source_repo`: a project's token
    /// cannot say that its package came from another project.
    pub fn check_source(
        &self,
        headers: &HeaderMap,
        right: Right,
        channel: &str,
        source_repo: &str,
    ) -> Result<String, AppError> {
        let token = self.authorize(headers, right, channel)?;
        let admits = |allowed: &String| match allowed.strip_suffix('*') {
            Some(start) => source_repo.starts_with(start),
            None => source_repo == allowed,
        };
        if !token.source_repos.is_empty() && !token.source_repos.iter().any(admits) {
            return Err(AppError::forbidden(format!(
                "token '{}' may not upload what is built from '{source_repo}'",
                token.name
            )));
        }
        Ok(token.name.clone())
    }

    /// The name of the token a request carries, when it holds `right` on
    /// `channel`.
    pub fn check(&self, headers: &HeaderMap, right: Right, channel: &str) -> Result<String, AppError> {
        Ok(self.authorize(headers, right, channel)?.name.clone())
    }

    fn authorize(&self, headers: &HeaderMap, right: Right, channel: &str) -> Result<&TokenConfig, AppError> {
        let sent = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token.trim())
            .filter(|token| !token.is_empty())
            .ok_or_else(|| AppError::unauthorized("a bearer token is required"))?;
        let hash: [u8; 32] = Sha256::digest(sent.as_bytes()).into();
        // Every token is compared, every byte of it: how long a refusal takes
        // says nothing about the hashes.
        let mut found = None;
        for token in &self.0 {
            let difference = token.hash.iter().zip(&hash).fold(0, |d, (a, b)| d | (a ^ b));
            if difference == 0 {
                found = Some(&token.config);
            }
        }
        let token = found.ok_or_else(|| AppError::unauthorized("unknown token"))?;
        let allowed = token.can.contains(&right)
            && (token.channels.is_empty() || token.channels.iter().any(|c| c == channel));
        if !allowed {
            return Err(AppError::forbidden(format!(
                "token '{}' may not {} on channel '{channel}'",
                token.name,
                match right {
                    Right::Upload => "upload",
                    Right::Promote => "promote",
                    Right::Groups => "set the groups",
                }
            )));
        }
        Ok(token)
    }
}

/// A new token and the hash to configure.
pub fn new_token() -> (String, String) {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let token = format!("sst_{}", hex::encode(bytes));
    let hash = hex::encode(Sha256::digest(token.as_bytes()));
    (token, hash)
}

/// Refuse a change through the management API or the web UI to a channel's own
/// repository, view or environment: those routes ask for no token.
pub async fn guard_channels(State(channels): State<Arc<Channels>>, request: Request, next: Next) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        let path = request.uri().path();
        // Ids are never escaped, and an escaped one would be decoded after this.
        if path.contains('%') {
            return AppError::bad_request("escaped path").into_response();
        }
        if path.split('/').any(|segment| channels.managed().contains(segment)) {
            return AppError::forbidden("this belongs to a channel: use /api/v1/channels").into_response();
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        headers
    }

    #[test]
    fn rights_and_channels() {
        let (token, sha256) = new_token();
        let tokens = Tokens::new(&[TokenConfig {
            name: "ci".into(),
            sha256,
            can: vec![Right::Upload],
            channels: vec!["storm-rust".into()],
            source_repos: vec![],
        }])
        .unwrap();
        let status = |h: &HeaderMap, right, channel| tokens.check(h, right, channel).map_err(|e| e.status.as_u16());
        assert_eq!(status(&bearer(&token), Right::Upload, "storm-rust"), Ok("ci".to_string()));
        assert_eq!(status(&bearer(&token), Right::Promote, "storm-rust"), Err(403));
        assert_eq!(status(&bearer(&token), Right::Upload, "other"), Err(403));
        assert_eq!(status(&bearer("wrong"), Right::Upload, "storm-rust"), Err(401));
        assert_eq!(status(&HeaderMap::new(), Right::Upload, "storm-rust"), Err(401));
    }

    #[test]
    fn a_project_uploads_only_what_it_built() {
        let (token, sha256) = new_token();
        let tokens = Tokens::new(&[TokenConfig {
            name: "stormkernel".into(),
            sha256,
            can: vec![Right::Upload],
            channels: vec!["stormkernel".into()],
            source_repos: vec!["glennswest/stormkernel*".into(), "glennswest/tools".into()],
        }])
        .unwrap();
        let status = |channel, repo| {
            tokens.check_source(&bearer(&token), Right::Upload, channel, repo).map_err(|e| e.status.as_u16())
        };
        for repo in ["glennswest/stormkernel", "glennswest/stormkernel-net", "glennswest/tools"] {
            assert_eq!(status("stormkernel", repo), Ok("stormkernel".to_string()), "{repo}");
        }
        for repo in ["glennswest/sqlair", "glennswest/tools2", "x/glennswest/stormkernel", ""] {
            assert_eq!(status("stormkernel", repo), Err(403), "{repo}");
        }
        assert_eq!(status("sqlair", "glennswest/stormkernel"), Err(403));
    }

    #[test]
    fn a_bad_hash_is_refused() {
        let token = TokenConfig { name: "x".into(), sha256: "abc".into(), can: vec![], channels: vec![], source_repos: vec![] };
        assert!(Tokens::new(&[token]).is_err());
    }
}
