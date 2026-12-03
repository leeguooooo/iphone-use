//! JSON Web Token checks for account sign-in (docs/design/accounts.md).
//!
//! Only what the accounts feature needs: RS256 and ES256 signatures against a
//! JWKS, and the claim rules the relay applies too (issuer, audience, expiry
//! with leeway, subject, tenant). Signatures are checked with ring, which the
//! daemon already carries for TLS.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::Value;

/// Seconds a clock may be off between the IdP and this machine.
pub const LEEWAY_SECS: u64 = 60;
/// A token longer than this is refused before any parsing.
pub const MAX_TOKEN_LEN: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JwtError {
    /// Not three base64url parts of JSON, or a header we do not accept.
    Malformed(&'static str),
    /// No key in the set carries the token's `kid` (a refetch may help).
    UnknownKid,
    /// The signature does not verify with the key the `kid` names.
    BadSignature,
    /// The signature is good but a claim is not what we expect.
    Claim(String),
}

impl std::fmt::Display for JwtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JwtError::Malformed(what) => write!(f, "malformed token: {what}"),
            JwtError::UnknownKid => {
                write!(f, "the token is signed with a key the issuer does not list")
            }
            JwtError::BadSignature => write!(f, "bad signature"),
            JwtError::Claim(what) => write!(f, "{what}"),
        }
    }
}

/// What a token must say.
#[derive(Debug, Clone)]
pub struct Expect<'a> {
    pub issuer: &'a str,
    /// One accepted audience; `aud` (string or array) must contain it, or
    /// `azp` must equal it (providers such as Keycloak put the client there).
    pub audience: &'a str,
    pub sub: Option<&'a str>,
    /// Compared only when the token carries a `tid` too.
    pub tid: Option<&'a str>,
    /// Unix seconds.
    pub now: u64,
}

fn b64(part: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(part.trim_end_matches('=')).ok()
}

/// The payload of a token as JSON, without checking anything. For tokens that
/// came straight from the token endpoint over TLS.
pub fn unverified_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    serde_json::from_slice(&b64(payload)?).ok()
}

/// The header's `kid`, if any (for picking the key set to fetch).
pub fn kid(token: &str) -> Option<String> {
    let header: Value = serde_json::from_slice(&b64(token.split('.').next()?)?).ok()?;
    header["kid"].as_str().map(str::to_string)
}

/// Verify `token` against `keys` (the `keys` array of a JWKS) and the
/// claim rules; the claims on success.
pub fn verify(token: &str, keys: &[Value], expect: &Expect<'_>) -> Result<Value, JwtError> {
    if token.len() > MAX_TOKEN_LEN {
        return Err(JwtError::Malformed("too long"));
    }
    let mut parts = token.split('.');
    let (Some(h), Some(p), Some(s), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(JwtError::Malformed("not three parts"));
    };
    let header: Value = b64(h)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or(JwtError::Malformed("header"))?;
    let signature = b64(s).ok_or(JwtError::Malformed("signature"))?;
    let alg = header["alg"]
        .as_str()
        .ok_or(JwtError::Malformed("no alg"))?;
    if alg != "RS256" && alg != "ES256" {
        return Err(JwtError::Malformed("alg must be RS256 or ES256"));
    }
    if header.get("crit").is_some() {
        return Err(JwtError::Malformed("crit header"));
    }
    let kid = header["kid"].as_str();
    // Keys that may sign with this alg; the kid (when present) picks one.
    let candidates: Vec<&Value> = keys
        .iter()
        .filter(|key| key_fits(key, alg))
        .filter(|key| kid.is_none_or(|kid| key["kid"].as_str() == Some(kid)))
        .collect();
    if candidates.is_empty() {
        return Err(if kid.is_some() {
            JwtError::UnknownKid
        } else {
            JwtError::Malformed("no kid")
        });
    }
    let message = &token.as_bytes()[..h.len() + 1 + p.len()];
    if !candidates
        .iter()
        .any(|key| signature_ok(key, alg, message, &signature))
    {
        return Err(JwtError::BadSignature);
    }
    let claims: Value = b64(p)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or(JwtError::Malformed("payload"))?;
    check_claims(&claims, expect)?;
    Ok(claims)
}

/// Whether `key` is of the kind `alg` needs: an RS256 header cannot be checked
/// against an EC key and the other way round.
fn key_fits(key: &Value, alg: &str) -> bool {
    if key["use"].as_str().is_some_and(|u| u != "sig") {
        return false;
    }
    if key["alg"].as_str().is_some_and(|a| a != alg) {
        return false;
    }
    match alg {
        "RS256" => key["kty"] == "RSA",
        "ES256" => key["kty"] == "EC" && key["crv"] == "P-256",
        _ => false,
    }
}

fn signature_ok(key: &Value, alg: &str, message: &[u8], signature: &[u8]) -> bool {
    use ring::signature;
    let field = |name: &str| key[name].as_str().and_then(b64);
    match alg {
        "RS256" => {
            let (Some(n), Some(e)) = (field("n"), field("e")) else {
                return false;
            };
            signature::RsaPublicKeyComponents { n: &n, e: &e }
                .verify(&signature::RSA_PKCS1_2048_8192_SHA256, message, signature)
                .is_ok()
        }
        "ES256" => {
            let (Some(x), Some(y)) = (field("x"), field("y")) else {
                return false;
            };
            if x.len() != 32 || y.len() != 32 {
                return false;
            }
            let mut point = Vec::with_capacity(65);
            point.push(0x04);
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point)
                .verify(message, signature)
                .is_ok()
        }
        _ => false,
    }
}

fn check_claims(claims: &Value, expect: &Expect<'_>) -> Result<(), JwtError> {
    let claim = |what: String| Err(JwtError::Claim(what));
    let same_issuer = |a: &str, b: &str| a.trim_end_matches('/') == b.trim_end_matches('/');
    match claims["iss"].as_str() {
        Some(iss) if same_issuer(iss, expect.issuer) => {}
        _ => return claim("issued by another identity provider".into()),
    }
    let aud_ok = match &claims["aud"] {
        Value::String(aud) => aud == expect.audience,
        Value::Array(list) => list.iter().any(|aud| aud.as_str() == Some(expect.audience)),
        _ => false,
    } || claims["azp"].as_str() == Some(expect.audience);
    if !aud_ok {
        return claim("not issued to the iPhone app".into());
    }
    // An ID token carries the same audience: only access tokens stand in
    // for a pairing code.
    if claims["token_use"].as_str().is_some_and(|use_| use_ != "access") {
        return claim("not an access token".into());
    }
    let Some(exp) = claims["exp"].as_u64() else {
        return claim("no expiry".into());
    };
    if expect.now > exp.saturating_add(LEEWAY_SECS) {
        return claim("expired".into());
    }
    for key in ["nbf", "iat"] {
        if let Some(at) = claims[key].as_u64() {
            if at > expect.now.saturating_add(LEEWAY_SECS) {
                return claim(format!("{key} is in the future"));
            }
        } else if claims.get(key).is_some_and(|v| !v.is_null()) {
            return claim(format!("{key} is not a number"));
        }
    }
    if let Some(sub) = expect.sub {
        if claims["sub"].as_str() != Some(sub) {
            return claim("signed in to a different account".into());
        }
    }
    if let (Some(want), Some(got)) = (expect.tid, claims["tid"].as_str()) {
        if want != got {
            return claim("from a different tenant".into());
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_keys {
    //! Signing helpers for tests: a P-256 key made per run and a fixed RSA key
    //! (ring cannot generate RSA keys).

    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{self, KeyPair as _};
    use serde_json::json;

    /// A 2048-bit RSA key, PKCS#8 DER, base64. Test only.
    const RSA_PKCS8: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDqUgynYRXZKZRaEwpwxuDQGqTHS4bobvs/F/ifd/pVS7Lv/N/oXXrYRTX+kT0entUCBTmMxNHWpSEWMr9DrRdyB/9b4e6mVddUpkqZi/zlevXG66mHNMZG2rIn8P7AC1zYDzTMb8GaIlGm8QefBXc20Y161lVfJOxZMox6YW0R+Kf3JbkDxRq9jnMMSFoktNzBX3P1tmULDUJYsTzpXzPz/l5ibEO+paYK+EqK3zKJNHgGQoAbRI6w4rL7dshSoXEnSIZ6w58XszYUjA9vFdpfCPb7twlR8PFni77j+AmMgwYB4n6Kg1tLEBsTsNiemObDgSQ9Y98hgg5DNTPhjrPVAgMBAAECggEAJTN5FFLO0e8uwR0wRWbhttBgFE76oGjMRUBURdcZvJR72GucjcrXj8HvOFcNLdEYLs2vDRkLWolVZy2P3Zn7tKwt38PPLIPI38TV56pIsJM0tYvhGpjnmMSsT7iMbWdwalIBtypQAZ1MutUd+WJ4ApFC5btlCum1B1VF5cEVfKpgkqUfGDAzLr9p3GditLdjX1FzKdH7Jz3z/nyZrOKk1pXWYTwAEyU0N3UQ9CDqzo+Pd/Gqc/LaaQJC0sjBARLqzCGPJGXYF8NfnWzxhqt7Bi9kk7v4jMvtIB4BORxrFMUA3tnh9sEswSJLI54lPiJgtOeySYMCQ72aAQAshkPe8QKBgQD5Egg/SswPNf5KH7iCkkRnTKRpYhBnQbKEfouCMl9NC+fPqpjHZBCTnerNLymM07hp63x5Vt8g3zlHX/jrniyayt5NwyBIZneVc4chU7kKB3xp8yksj6RdGLTvETw8cC2lG79iVUBDxJ1CvlP2lJX1i1qoOIbg4ltuLND27oZmUQKBgQDw1vaFbsJtUFlbi6JJTVxfnV5mqENcMX0oMVeXgbSQkjcfN2nzclY/qbN71x1l/z0hF7zevVPI/jjK9z6oxqQLJ3bUoocsW7WxDqQ/0hQ1WBYRwE8dYZ+2Zu+H1bHmQ4gwU+u378bMNEzi7X7dXqcnfTdwKSv0D4IcHuAoABsgRQKBgQC/9BG/FZomruoHnmLI3okxQ3QCc71Ilu1KB2zlLoUcD+zbsxKDuK691Zq7/3j6O8GIgCAyM61K3D58r45bqE+gDHE/ZP5gTfgjiiG+oZOeEx7jWK+G1D1MMlpfVN0jhyDmengJBMK+d6zrX1u+Uc0wq/F2a/onHsxwIMH7TODvwQKBgHGHE0wQyuvWnViu+MAPDIUx3GcN2DrkRTgmEkEj7ibcFcnMSFBuzENUTnwJCh2jdIBd/TUOECnF1KWwaMQMZxWu87AGMSvyyzH8UeaXs9j1fem+Ok0CUNQdr7nbPPHrUY5ecNYS3CY0XS33f/7/+FGAEBr5/XMdwFpbH5Ubf631AoGAdLbLXm0cykGH+0CBvXqYTM15s+DXd0evZdOivvNVqfaLR9m8M5V1H85OqX7c4XpTktou+cL/X0ZEnKm8tvIUldC1s1Y69xyGt2aee0Tfa9eNbc88fTejSdma7JGa0qWEyu2DmI7t6N3crOawVQlybLU+oU/+eHCOkXj0AdgF6kE=";

    type SignFn = Box<dyn Fn(&[u8]) -> Vec<u8> + Send + Sync>;

    pub struct Signer {
        pub kid: String,
        pub jwk: Value,
        sign: SignFn,
        alg: &'static str,
    }

    impl Signer {
        pub fn es256(kid: &str) -> Signer {
            let rng = SystemRandom::new();
            let pkcs8 = signature::EcdsaKeyPair::generate_pkcs8(
                &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
                &rng,
            )
            .unwrap();
            let pair = signature::EcdsaKeyPair::from_pkcs8(
                &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
                pkcs8.as_ref(),
                &rng,
            )
            .unwrap();
            let public = pair.public_key().as_ref().to_vec();
            let jwk = json!({
                "kty": "EC", "crv": "P-256", "kid": kid, "use": "sig", "alg": "ES256",
                "x": URL_SAFE_NO_PAD.encode(&public[1..33]),
                "y": URL_SAFE_NO_PAD.encode(&public[33..65]),
            });
            Signer {
                kid: kid.to_string(),
                jwk,
                alg: "ES256",
                sign: Box::new(move |message| {
                    pair.sign(&SystemRandom::new(), message)
                        .unwrap()
                        .as_ref()
                        .to_vec()
                }),
            }
        }

        pub fn rs256(kid: &str) -> Signer {
            use base64::engine::general_purpose::STANDARD;
            let der = STANDARD.decode(RSA_PKCS8).unwrap();
            let pair = signature::RsaKeyPair::from_pkcs8(&der).unwrap();
            let components: signature::RsaPublicKeyComponents<Vec<u8>> = pair.public().into();
            let jwk = json!({
                "kty": "RSA", "kid": kid, "use": "sig", "alg": "RS256",
                "n": URL_SAFE_NO_PAD.encode(&components.n),
                "e": URL_SAFE_NO_PAD.encode(&components.e),
            });
            Signer {
                kid: kid.to_string(),
                jwk,
                alg: "RS256",
                sign: Box::new(move |message| {
                    let mut out = vec![0u8; pair.public().modulus_len()];
                    pair.sign(
                        &signature::RSA_PKCS1_SHA256,
                        &SystemRandom::new(),
                        message,
                        &mut out,
                    )
                    .unwrap();
                    out
                }),
            }
        }

        /// A token with this header `kid` and `claims`.
        pub fn token(&self, claims: &Value) -> String {
            self.token_with_kid(&self.kid, claims)
        }

        pub fn token_with_kid(&self, kid: &str, claims: &Value) -> String {
            let header = json!({ "alg": self.alg, "typ": "JWT", "kid": kid });
            let signing_input = format!(
                "{}.{}",
                URL_SAFE_NO_PAD.encode(header.to_string()),
                URL_SAFE_NO_PAD.encode(claims.to_string())
            );
            let signature = (self.sign)(signing_input.as_bytes());
            format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(signature))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_keys::Signer;
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_764_790_000;

    fn claims() -> Value {
        json!({
            "iss": "https://id.example", "aud": ["app-client", "other"], "sub": "user-1",
            "tid": "tenant-a", "exp": NOW + 600, "iat": NOW - 10, "nbf": NOW - 10,
        })
    }

    fn expect() -> Expect<'static> {
        Expect {
            issuer: "https://id.example",
            audience: "app-client",
            sub: Some("user-1"),
            tid: Some("tenant-a"),
            now: NOW,
        }
    }

    fn check(signer: &Signer, keys: &[Value], token: &str) -> Result<Value, JwtError> {
        let _ = signer;
        verify(token, keys, &expect())
    }

    #[test]
    fn a_good_token_verifies_with_either_algorithm() {
        for signer in [Signer::es256("ec-1"), Signer::rs256("rsa-1")] {
            let keys = vec![signer.jwk.clone()];
            let got = check(&signer, &keys, &signer.token(&claims())).unwrap();
            assert_eq!(got["sub"], "user-1");
            // `aud` as a plain string works too.
            let mut c = claims();
            c["aud"] = json!("app-client");
            assert!(check(&signer, &keys, &signer.token(&c)).is_ok());
            // Keycloak style: aud names another resource, azp is the app.
            c["aud"] = json!("account");
            c["azp"] = json!("app-client");
            c["token_use"] = json!("access");
            assert!(check(&signer, &keys, &signer.token(&c)).is_ok());
            // No tid in the token: not compared.
            let mut c = claims();
            c.as_object_mut().unwrap().remove("tid");
            assert!(check(&signer, &keys, &signer.token(&c)).is_ok());
        }
    }

    #[test]
    fn each_claim_rule_refuses() {
        let signer = Signer::es256("ec-1");
        let keys = vec![signer.jwk.clone()];
        let refuse = |edit: &dyn Fn(&mut Value)| {
            let mut c = claims();
            edit(&mut c);
            match check(&signer, &keys, &signer.token(&c)) {
                Err(JwtError::Claim(why)) => why,
                other => panic!("expected a claim error, got {other:?}"),
            }
        };
        assert!(refuse(&|c| c["iss"] = json!("https://evil.example")).contains("identity provider"));
        assert!(refuse(&|c| c["aud"] = json!("cli-client")).contains("iPhone app"));
        assert!(refuse(&|c| c["aud"] = json!(["cli-client"])).contains("iPhone app"));
        // A CLI token whose authorized party is the CLI is still refused.
        assert!(refuse(&|c| {
            c["aud"] = json!("account");
            c["azp"] = json!("cli-client");
        })
        .contains("iPhone app"));
        assert!(refuse(&|c| c["token_use"] = json!("id")).contains("access token"));
        assert!(refuse(&|c| c["exp"] = json!(NOW - LEEWAY_SECS - 1)).contains("expired"));
        assert!(refuse(&|c| {
            c.as_object_mut().unwrap().remove("exp");
        })
        .contains("expiry"));
        assert!(refuse(&|c| c["nbf"] = json!(NOW + LEEWAY_SECS + 5)).contains("nbf"));
        assert!(refuse(&|c| c["iat"] = json!(NOW + LEEWAY_SECS + 5)).contains("iat"));
        assert!(refuse(&|c| c["sub"] = json!("user-2")).contains("different account"));
        assert!(refuse(&|c| c["tid"] = json!("tenant-b")).contains("tenant"));
        // Within the leeway is fine.
        let mut c = claims();
        c["exp"] = json!(NOW - LEEWAY_SECS + 1);
        c["nbf"] = json!(NOW + LEEWAY_SECS - 1);
        assert!(check(&signer, &keys, &signer.token(&c)).is_ok());
    }

    #[test]
    fn keys_and_signatures_are_checked() {
        let signer = Signer::es256("ec-1");
        let other = Signer::es256("ec-1");
        let rsa = Signer::rs256("rsa-1");
        let keys = vec![signer.jwk.clone(), rsa.jwk.clone()];
        // Unknown kid.
        assert_eq!(
            check(&signer, &keys, &signer.token_with_kid("nope", &claims())),
            Err(JwtError::UnknownKid)
        );
        // Same kid, different key: bad signature.
        assert_eq!(
            check(&other, &keys, &other.token(&claims())),
            Err(JwtError::BadSignature)
        );
        // A tampered payload.
        let token = signer.token(&claims());
        let mut parts: Vec<&str> = token.split('.').collect();
        let mut forged = claims();
        forged["sub"] = json!("user-1");
        forged["exp"] = json!(NOW + 99_999);
        let forged = URL_SAFE_NO_PAD.encode(forged.to_string());
        parts[1] = &forged;
        assert_eq!(
            check(&signer, &keys, &parts.join(".")),
            Err(JwtError::BadSignature)
        );
        // A tampered RS256 signature.
        let token = rsa.token(&claims());
        let (head, sig) = token.rsplit_once('.').unwrap();
        let mut sig = URL_SAFE_NO_PAD.decode(sig).unwrap();
        sig[10] ^= 1;
        let bad = format!("{head}.{}", URL_SAFE_NO_PAD.encode(sig));
        assert_eq!(check(&rsa, &keys, &bad), Err(JwtError::BadSignature));
        // An RS256 header naming the EC key's kid: alg and key kind must match.
        let swapped = rsa.token_with_kid("ec-1", &claims());
        assert_eq!(check(&rsa, &keys, &swapped), Err(JwtError::UnknownKid));
    }

    #[test]
    fn other_algorithms_and_junk_are_malformed() {
        let header = URL_SAFE_NO_PAD.encode(json!({"alg": "none", "kid": "ec-1"}).to_string());
        let payload = URL_SAFE_NO_PAD.encode(claims().to_string());
        let none = format!("{header}.{payload}.");
        assert!(matches!(
            verify(&none, &[], &expect()),
            Err(JwtError::Malformed(_))
        ));
        let header = URL_SAFE_NO_PAD.encode(json!({"alg": "HS256", "kid": "ec-1"}).to_string());
        assert!(matches!(
            verify(&format!("{header}.{payload}.x"), &[], &expect()),
            Err(JwtError::Malformed(_))
        ));
        assert!(matches!(
            verify("a.b", &[], &expect()),
            Err(JwtError::Malformed(_))
        ));
        assert!(matches!(
            verify(&"a".repeat(MAX_TOKEN_LEN + 1), &[], &expect()),
            Err(JwtError::Malformed(_))
        ));
        assert_eq!(
            unverified_claims(&format!("{header}.{payload}.x")).unwrap()["sub"],
            "user-1"
        );
    }
}
