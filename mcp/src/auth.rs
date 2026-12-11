//! OAuth 2.1 resource-server auth for the HTTP transport
//! (issue #11, ADR-009).
//!
//! When the operator configures an issuer + HS256 secret, the HTTP
//! transport becomes an OAuth 2.1 resource server:
//!
//! - Protected resource metadata (RFC 9728) is served at
//!   `GET /.well-known/oauth-protected-resource`.
//! - Every `POST /mcp` must carry `Authorization: Bearer <JWT>`.
//!   The JWT is validated as a resource server must: signature
//!   (HS256, HMAC-SHA256 via the `sha2` crate already in the tree),
//!   `iss` exactly equals the configured issuer (the RFC 9207
//!   issuer-identification value the client obtained from the
//!   authorization server), `aud` contains this resource (RFC 8707
//!   resource indicators — a token minted for another resource is
//!   rejected), `exp` is in the future (with a small clock leeway),
//!   and the `scope` claim grants the scope the called tool needs.
//! - Scopes: `functions.search` for `functions.search`;
//!   `functions.execute` for `functions.execute`,
//!   `functions.execute_batch`, `functions.register` and
//!   `functions.unregister` (the issue groups execute/register
//!   under the execute scope). `server/discover` and `tools/list`
//!   require any valid token (no tool scope).
//! - Failures are spec-shaped: 401 with a `WWW-Authenticate: Bearer`
//!   challenge pointing at the resource metadata for missing /
//!   invalid tokens; 403 with `error="insufficient_scope"` and the
//!   required scope in the challenge for a valid token that lacks
//!   the scope.
//!
//! Stdio mode is untouched and unauthenticated: it is a local pipe
//! owned by the user who launched the process (trusted-local,
//! documented in ADR-009).
//!
//! Big O: validation is O(token bytes) — three base64url decodes,
//! two HMAC passes over the signing input, and a constant-time
//! signature comparison. Per request, no allocation beyond the
//! decoded claims.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Scope required to call `functions.search`.
pub const SCOPE_SEARCH: &str = "functions.search";
/// Scope required to call the execute/register family.
pub const SCOPE_EXECUTE: &str = "functions.execute";
/// All scopes this resource server understands / advertises.
pub const SCOPES_SUPPORTED: [&str; 2] = [SCOPE_SEARCH, SCOPE_EXECUTE];

/// Path of the RFC 9728 protected-resource metadata document.
pub const METADATA_PATH: &str = "/.well-known/oauth-protected-resource";

/// Clock leeway (seconds) applied to `exp`/`nbf`.
pub const CLOCK_LEEWAY_SECS: u64 = 60;

/// Operator configuration for the resource server.
#[derive(Clone)]
pub struct AuthConfig {
    /// Expected `iss` (the authorization server's issuer URL).
    pub issuer: String,
    /// This resource's identifier; tokens must name it in `aud`.
    pub resource: String,
    /// HS256 shared secret (bytes).
    pub secret: Vec<u8>,
}

impl AuthConfig {
    /// RFC 9728 metadata document for this resource.
    pub fn metadata(&self) -> Value {
        serde_json::json!({
            "resource": self.resource,
            "authorization_servers": [self.issuer],
            "scopes_supported": SCOPES_SUPPORTED,
            "bearer_methods_supported": ["header"],
            "resource_documentation": "https://github.com/AIKitLLC/rul-mcp-wasm",
        })
    }

    /// The `WWW-Authenticate` challenge for a 401 (no `error`, or
    /// `error="invalid_token"` when a token was presented and
    /// rejected) — RFC 9728 §5.1 / RFC 6750 §3.
    pub fn challenge(&self, error: Option<&str>) -> String {
        let meta = format!("{}{}", self.resource.trim_end_matches('/'), METADATA_PATH);
        match error {
            Some(e) => format!(
                "Bearer resource_metadata=\"{meta}\", error=\"{e}\", scope=\"{} {}\"",
                SCOPE_SEARCH, SCOPE_EXECUTE
            ),
            None => format!(
                "Bearer resource_metadata=\"{meta}\", scope=\"{} {}\"",
                SCOPE_SEARCH, SCOPE_EXECUTE
            ),
        }
    }

    /// Challenge for a 403 insufficient-scope response (RFC 6750 §3):
    /// names the ONE scope the call required.
    pub fn insufficient_scope_challenge(&self, required: &str) -> String {
        let meta = format!("{}{}", self.resource.trim_end_matches('/'), METADATA_PATH);
        format!(
            "Bearer resource_metadata=\"{meta}\", error=\"insufficient_scope\", scope=\"{required}\""
        )
    }

    /// Validate a bearer token; on success return its scope set.
    /// `now_secs` is injected so tests are deterministic.
    pub fn validate(&self, token: &str, now_secs: u64) -> Result<Vec<String>, AuthError> {
        let mut parts = token.split('.');
        let (Some(h), Some(p), Some(s)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(AuthError::Malformed);
        };
        if parts.next().is_some() || h.is_empty() || p.is_empty() || s.is_empty() {
            return Err(AuthError::Malformed);
        }
        let header_bytes = b64url_decode(h).ok_or(AuthError::Malformed)?;
        let header: Value =
            serde_json::from_slice(&header_bytes).map_err(|_| AuthError::Malformed)?;
        // Algorithm is pinned: anything else (none, RS256 confusion,
        // HS384...) is rejected before signature work.
        if header.get("alg").and_then(Value::as_str) != Some("HS256") {
            return Err(AuthError::WrongAlgorithm);
        }
        if let Some(typ) = header.get("typ").and_then(Value::as_str) {
            if !typ.eq_ignore_ascii_case("JWT") && !typ.eq_ignore_ascii_case("at+jwt") {
                return Err(AuthError::Malformed);
            }
        }
        let signature = b64url_decode(s).ok_or(AuthError::Malformed)?;
        let signing_input = format!("{h}.{p}");
        let expected = hmac_sha256(&self.secret, signing_input.as_bytes());
        if !constant_time_eq(&expected, &signature) {
            return Err(AuthError::BadSignature);
        }
        let payload_bytes = b64url_decode(p).ok_or(AuthError::Malformed)?;
        let claims: Value =
            serde_json::from_slice(&payload_bytes).map_err(|_| AuthError::Malformed)?;
        // RFC 9207: the iss the client was told to expect must match
        // the token's iss exactly — no prefix or case games.
        if claims.get("iss").and_then(Value::as_str) != Some(self.issuer.as_str()) {
            return Err(AuthError::WrongIssuer);
        }
        // RFC 8707: the token must have been minted FOR this resource.
        let aud_ok = match claims.get("aud") {
            Some(Value::String(a)) => a == &self.resource,
            Some(Value::Array(list)) => list
                .iter()
                .any(|a| a.as_str() == Some(self.resource.as_str())),
            _ => false,
        };
        if !aud_ok {
            return Err(AuthError::WrongAudience);
        }
        let exp = claims
            .get("exp")
            .and_then(Value::as_u64)
            .ok_or(AuthError::Malformed)?;
        if now_secs > exp.saturating_add(CLOCK_LEEWAY_SECS) {
            return Err(AuthError::Expired);
        }
        if let Some(nbf) = claims.get("nbf").and_then(Value::as_u64) {
            if now_secs.saturating_add(CLOCK_LEEWAY_SECS) < nbf {
                return Err(AuthError::NotYetValid);
            }
        }
        let scopes = claims
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split_whitespace()
            .map(str::to_string)
            .collect();
        Ok(scopes)
    }
}

/// Why a token was rejected. Messages are deliberately generic on
/// the wire (no oracle for which check failed beyond the spec's
/// `invalid_token`); the variants exist for tests and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    Malformed,
    WrongAlgorithm,
    BadSignature,
    WrongIssuer,
    WrongAudience,
    Expired,
    NotYetValid,
}

impl AuthError {
    pub fn message(&self) -> &'static str {
        match self {
            AuthError::Malformed => "invalid token: malformed JWT",
            AuthError::WrongAlgorithm => "invalid token: alg must be HS256",
            AuthError::BadSignature => "invalid token: signature verification failed",
            AuthError::WrongIssuer => "invalid token: issuer mismatch",
            AuthError::WrongAudience => "invalid token: audience is not this resource",
            AuthError::Expired => "invalid token: expired",
            AuthError::NotYetValid => "invalid token: not yet valid",
        }
    }
}

/// The scope a JSON-RPC request needs, given its body method/tool.
/// `None` = any valid token suffices (discover, tools/list,
/// notifications, and non-tool methods the shared handler will
/// reject on its own merits — auth must not invent a scope for a
/// method that does not exist).
pub fn required_scope(body_method: &str, tool_name: Option<&str>) -> Option<&'static str> {
    if body_method != "tools/call" {
        return None;
    }
    match tool_name {
        Some("functions.search") => Some(SCOPE_SEARCH),
        Some(
            "functions.execute"
            | "functions.execute_batch"
            | "functions.register"
            | "functions.unregister",
        ) => Some(SCOPE_EXECUTE),
        _ => None,
    }
}

/// Current unix time in seconds (the only clock read in the crate's
/// auth path; tests inject `now_secs` into `validate` instead).
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// HMAC-SHA256 (RFC 2104) built on the `sha2` crate's Sha256.
fn hmac_sha256(key: &[u8], message: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = Sha256::digest(key);
        key_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; BLOCK];
    let mut opad = [0u8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] = key_block[i] ^ 0x36;
        opad[i] = key_block[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().to_vec()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// base64url decode WITHOUT padding (RFC 4648 §5), as used by JWT.
/// Returns None on any character outside the alphabet.
pub fn b64url_decode(input: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a') as u32 + 26),
            b'0'..=b'9' => Some((c - b'0') as u32 + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4 + 3);
    let mut acc: u32 = 0;
    let mut nbits: u32 = 0;
    for &c in bytes {
        acc = (acc << 6) | val(c)?;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
    }
    Some(out)
}

/// base64url encode without padding — used by tests (and any local
/// token tooling) to mint tokens; the server itself never mints.
pub fn b64url_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0] as u32,
            *chunk.get(1).unwrap_or(&0) as u32,
            *chunk.get(2).unwrap_or(&0) as u32,
        ];
        let n = (b[0] << 16) | (b[1] << 8) | b[2];
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

/// Mint an HS256 JWT with the given claims — TEST/TOOLING ONLY
/// (a stand-in authorization server for the e2e gate; production
/// tokens come from the operator's real AS).
pub fn mint_token(secret: &[u8], claims: &Value) -> String {
    let header = b64url_encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = b64url_encode(claims.to_string().as_bytes());
    let signing_input = format!("{header}.{payload}");
    let sig = b64url_encode(&hmac_sha256(secret, signing_input.as_bytes()));
    format!("{signing_input}.{sig}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg() -> AuthConfig {
        AuthConfig {
            issuer: "https://issuer.example".into(),
            resource: "https://mcp.example".into(),
            secret: b"test-secret".to_vec(),
        }
    }
    fn good_claims() -> Value {
        json!({"iss": "https://issuer.example", "aud": "https://mcp.example",
               "exp": 2_000_000_000u64, "scope": "functions.search functions.execute"})
    }

    #[test]
    fn valid_token_passes_and_yields_scopes() {
        let c = cfg();
        let t = mint_token(&c.secret, &good_claims());
        let scopes = c.validate(&t, 1_700_000_000).expect("valid");
        assert_eq!(scopes, vec!["functions.search", "functions.execute"]);
    }

    #[test]
    fn tampered_wrong_iss_wrong_aud_expired_and_alg_none_are_rejected() {
        let c = cfg();
        let t = mint_token(&c.secret, &good_claims());
        // Tampered payload (re-encoded, stale signature).
        let parts: Vec<&str> = t.split('.').collect();
        let mut claims = good_claims();
        claims["scope"] = json!("functions.execute");
        let forged = format!(
            "{}.{}.{}",
            parts[0],
            b64url_encode(claims.to_string().as_bytes()),
            parts[2]
        );
        assert_eq!(
            c.validate(&forged, 1_700_000_000),
            Err(AuthError::BadSignature)
        );
        // Wrong secret.
        let t2 = mint_token(b"other-secret", &good_claims());
        assert_eq!(c.validate(&t2, 1_700_000_000), Err(AuthError::BadSignature));
        // Wrong issuer.
        let mut cl = good_claims();
        cl["iss"] = json!("https://evil.example");
        let t3 = mint_token(&c.secret, &cl);
        assert_eq!(c.validate(&t3, 1_700_000_000), Err(AuthError::WrongIssuer));
        // Wrong audience (token minted for another resource).
        let mut cl = good_claims();
        cl["aud"] = json!("https://other.example");
        let t4 = mint_token(&c.secret, &cl);
        assert_eq!(
            c.validate(&t4, 1_700_000_000),
            Err(AuthError::WrongAudience)
        );
        // Audience as an array containing this resource passes.
        let mut cl = good_claims();
        cl["aud"] = json!(["https://other.example", "https://mcp.example"]);
        let t5 = mint_token(&c.secret, &cl);
        assert!(c.validate(&t5, 1_700_000_000).is_ok());
        // Expired (beyond leeway).
        let mut cl = good_claims();
        cl["exp"] = json!(1_600_000_000u64);
        let t6 = mint_token(&c.secret, &cl);
        assert_eq!(c.validate(&t6, 1_700_000_000), Err(AuthError::Expired));
        // alg=none must never validate.
        let none_tok = format!(
            "{}.{}.",
            b64url_encode(br#"{"alg":"none","typ":"JWT"}"#),
            b64url_encode(good_claims().to_string().as_bytes())
        );
        assert!(c.validate(&none_tok, 1_700_000_000).is_err());
    }

    #[test]
    fn hmac_matches_rfc4231_test_case_1() {
        // RFC 4231 TC1: key = 0x0b x20, data = "Hi There".
        let out = hmac_sha256(&[0x0b; 20], b"Hi There");
        let hex: String = out.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }
}
