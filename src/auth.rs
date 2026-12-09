//! Who is calling. TLB doesn't sign anyone in: whatever does (a sign-in service, an identity
//! provider, a few lines of the application's own) gives the client a signed token, and TLB
//! checks the signature. The token is a JWT signed with HMAC-SHA256 and a shared secret.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::Value;
use sha2::Sha256;

/// The authenticated caller.
#[derive(Debug, Clone, PartialEq)]
pub struct Caller {
    /// Their id, bound as `:auth_user`.
    pub user: Value,
    /// Their role, if they have one, bound as `:auth_role`.
    pub role: Option<String>,
}

impl Caller {
    /// An id as it is bound: a number if it reads as one, since ids usually are.
    pub fn id(text: &str) -> Value {
        text.parse::<i64>().map_or(Value::from(text), Value::from)
    }
}

#[derive(Deserialize)]
struct Header {
    alg: String,
}

#[derive(Deserialize)]
struct Claims {
    sub: Value,
    exp: i64,
    #[serde(default)]
    nbf: Option<i64>,
    #[serde(default)]
    role: Option<String>,
}

/// Checks tokens signed with one secret.
pub struct Tokens {
    secret: Vec<u8>,
}

impl Tokens {
    pub fn new(secret: &str) -> Result<Tokens, String> {
        // A short secret can be guessed, and whoever guesses it can be anyone.
        if secret.len() < 32 {
            return Err("the token secret must be at least 32 characters".into());
        }
        Ok(Tokens {
            secret: secret.as_bytes().to_vec(),
        })
    }

    /// The caller a token names, or why it isn't accepted.
    pub fn verify(&self, token: &str) -> Result<Caller, &'static str> {
        self.verify_at(token, now())
    }

    fn verify_at(&self, token: &str, now: i64) -> Result<Caller, &'static str> {
        let mut parts = token.split('.');
        let (Some(header), Some(claims), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("it isn't a token");
        };
        let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).map_err(|_| "it isn't a token");
        let head: Header =
            serde_json::from_slice(&decode(header)?).map_err(|_| "it isn't a token")?;
        // Only the one algorithm: a token that picks its own (or "none") picks its own check.
        if head.alg != "HS256" {
            return Err("it isn't signed with HS256");
        }
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.secret).map_err(|_| "the secret is unusable")?;
        mac.update(header.as_bytes());
        mac.update(b".");
        mac.update(claims.as_bytes());
        // Compared in constant time.
        mac.verify_slice(&decode(signature)?)
            .map_err(|_| "its signature is wrong")?;

        let claims: Claims = serde_json::from_slice(&decode(claims)?)
            .map_err(|_| "it has no subject or no expiry")?;
        if claims.exp <= now {
            return Err("it has expired");
        }
        if claims.nbf.is_some_and(|nbf| nbf > now) {
            return Err("it isn't valid yet");
        }
        let user = match claims.sub {
            Value::String(s) if !s.is_empty() => Caller::id(&s),
            Value::Number(n) => Value::Number(n),
            _ => return Err("it has no subject"),
        };
        Ok(Caller {
            user,
            role: claims.role.filter(|r| !r.is_empty()),
        })
    }

    /// A token for `claims`, as a sign-in service would make it. For tests and for trying
    /// things out.
    pub fn sign(&self, claims: &Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret).expect("any length works");
        mac.update(format!("{header}.{claims}").as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        format!("{header}.{claims}.{signature}")
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SECRET: &str = "a-secret-that-is-long-enough-to-use";

    #[test]
    fn accepts_a_token_it_signed() {
        let tokens = Tokens::new(SECRET).unwrap();
        let token = tokens.sign(&json!({"sub": "42", "role": "admin", "exp": 2000}));
        let caller = tokens.verify_at(&token, 1000).unwrap();
        assert_eq!(caller.user, json!(42));
        assert_eq!(caller.role.as_deref(), Some("admin"));

        let token = tokens.sign(&json!({"sub": "9b2e-uuid", "exp": 2000}));
        let caller = tokens.verify_at(&token, 1000).unwrap();
        assert_eq!(caller.user, json!("9b2e-uuid"));
        assert_eq!(caller.role, None);
    }

    #[test]
    fn refuses_everything_else() {
        let tokens = Tokens::new(SECRET).unwrap();
        let good = tokens.sign(&json!({"sub": "42", "exp": 2000}));
        assert_eq!(tokens.verify_at(&good, 2000), Err("it has expired"));
        let early = tokens.sign(&json!({"sub": "42", "exp": 2000, "nbf": 1500}));
        assert_eq!(tokens.verify_at(&early, 1000), Err("it isn't valid yet"));
        let no_expiry = tokens.sign(&json!({"sub": "42"}));
        assert!(tokens.verify_at(&no_expiry, 1000).is_err());
        let nobody = tokens.sign(&json!({"sub": "", "exp": 2000}));
        assert_eq!(tokens.verify_at(&nobody, 1000), Err("it has no subject"));

        // Signed with another secret.
        let other = Tokens::new("another-secret-that-is-long-enough!").unwrap();
        let forged = other.sign(&json!({"sub": "1", "exp": 2000}));
        assert_eq!(tokens.verify_at(&forged, 1000), Err("its signature is wrong"));

        // The claims changed after signing.
        let mut parts: Vec<&str> = good.split('.').collect();
        let admin = URL_SAFE_NO_PAD.encode(json!({"sub": "1", "role": "admin", "exp": 2000}).to_string());
        parts[1] = &admin;
        assert_eq!(tokens.verify_at(&parts.join("."), 1000), Err("its signature is wrong"));

        // A token that says it needs no signature.
        let none = format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#),
            URL_SAFE_NO_PAD.encode(br#"{"sub":"1","exp":2000}"#)
        );
        assert_eq!(tokens.verify_at(&none, 1000), Err("it isn't signed with HS256"));
        assert!(tokens.verify_at("not.a.token", 1000).is_err());
        assert!(tokens.verify_at("", 1000).is_err());

        assert!(Tokens::new("short").is_err());
    }
}
