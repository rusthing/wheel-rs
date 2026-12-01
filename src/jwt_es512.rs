//! # JWT ES512 签发与验签
//!
//! 旧 `admAuth` 用的是 ES512（P-521 + SHA-512），而 `jsonwebtoken` 只支持到 ES384，
//! 所以这里直接用 `p521` 实现 JWS 的三段式编码。签发方（adm-svr）与验签方
//! （gatex）共用本模块，避免两边各写一份导致格式漂移。
//!
//! ## 格式
//!
//! ```text
//! base64url(header) . base64url(payload) . base64url(signature)
//! ```
//!
//! `header` 固定为 `{"alg":"ES512","typ":"JWT"}`，签名是 `r||s`（各 66 字节，
//! 共 132 字节），签的是前两段拼接后的 ASCII 字节。base64url 不带 padding。
//!
//! ## 验签的安全约束
//!
//! - **算法硬编码为 ES512**，绝不从 header 的 `alg` 分派。后者是攻击者可控的，
//!   读它再决定用哪种算法会打开 `alg=none` 和「公钥当 HMAC 密钥」两个经典漏洞。
//!   这里只把 header 当断言：解出来必须是固定值，否则拒绝。
//! - `aud`、`exp`、`nbf` 全部校验；不设 leeway，「过期就是过期」。
//! - `typ` 由调用方指定期望值（`access` / `refresh`），防止两类 token 串用。

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use p521::SecretKey;
use p521::ecdsa::{Signature, signature::Signer, signature::Verifier};
use p521::elliptic_curve::pkcs8::DecodePublicKey;
use p521::elliptic_curve::pkcs8::EncodePublicKey;
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 固定的 JWS header。签发时原样编码；验签时解出来必须是它。
pub const JWS_HEADER: &str = r#"{"alg":"ES512","typ":"JWT"}"#;

/// 签名密钥类型别名（供调用方缓存一次，避免每请求解析 PEM）
pub type SigningKey = p521::ecdsa::SigningKey;

/// 验签密钥类型别名
pub type VerifyingKey = p521::ecdsa::VerifyingKey;

/// ES512 签名长度：P-521 的 r、s 各 66 字节。
const SIGNATURE_LEN: usize = 132;

static NONCE_SEQ: AtomicU64 = AtomicU64::new(0);

/// # JWT 错误
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum JwtEs512Error {
    #[error("JWT 键格式无效: {0}")]
    InvalidKey(String),
    #[error("JWT 结构无效: {0}")]
    Malformed(String),
    #[error("JWT header 不被接受")]
    BadHeader,
    #[error("JWT 签名无效")]
    BadSignature,
    #[error("JWT 已过期")]
    Expired,
    #[error("JWT 尚未生效")]
    NotYetValid,
    #[error("JWT audience 不匹配")]
    BadAudience,
    #[error("JWT 类型不匹配: 期望 {expected}，实际 {actual}")]
    BadType { expected: String, actual: String },
    #[error("JWT claims 缺少字段: {0}")]
    MissingClaim(String),
}

/// # 从 PKCS#8 PEM 加载签名密钥
///
/// 用 `openssl ecparam -name secp521r1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt`
/// 生成私钥。调用方应把结果缓存（`OnceLock`），不要每请求解析。
pub fn load_signing_key(pem: &str) -> Result<SigningKey, JwtEs512Error> {
    let secret = SecretKey::from_pem(pem).map_err(|e| JwtEs512Error::InvalidKey(e.to_string()))?;
    Ok(SigningKey::from(secret))
}

/// # 从 SPKI PEM 加载验签公钥
///
/// 用 `openssl pkey -in private.pem -pubout` 从私钥导出。
pub fn load_verifying_key(pem: &str) -> Result<VerifyingKey, JwtEs512Error> {
    VerifyingKey::from_public_key_pem(pem).map_err(|e| JwtEs512Error::InvalidKey(e.to_string()))
}

/// # 从私钥派生 SPKI PEM 公钥
///
/// 供签发方启动时`打印公钥 / 自检`使用，避免运维手工导出时拷错。
pub fn public_key_pem(signing_key: &SigningKey) -> Result<String, JwtEs512Error> {
    signing_key
        .verifying_key()
        .to_public_key_pem(p521::elliptic_curve::pkcs8::LineEnding::LF)
        .map_err(|e| JwtEs512Error::InvalidKey(e.to_string()))
}

/// # 签一个 JWT
///
/// `claims` 必须是 JSON 对象，且至少包含调用方约定的时间/身份字段。
/// 本函数不替调用方补 `iat`/`exp`/`aud`——claims 完全由调用方决定，
/// 这样旧版 8 字段投影能逐字复刻。
pub fn sign(claims: &Value, key: &SigningKey) -> Result<String, JwtEs512Error> {
    if !claims.is_object() {
        return Err(JwtEs512Error::Malformed("claims 必须是 JSON 对象".into()));
    }
    let payload = serde_json::to_vec(claims)
        .map_err(|e| JwtEs512Error::Malformed(format!("claims 序列化失败: {e}")))?;
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(JWS_HEADER.as_bytes()),
        URL_SAFE_NO_PAD.encode(payload)
    );
    let signature: Signature = key.sign(signing_input.as_bytes());
    Ok(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(signature.to_bytes())
    ))
}

/// # 验签并取回 claims
///
/// `expected_typ` 传 `"access"` 或 `"refresh"`，防止两类 token 串用。
/// `expected_aud` 传配置里的 audience（旧版是 `admAuth`）。
pub fn verify(
    token: &str,
    key: &VerifyingKey,
    expected_aud: &str,
    expected_typ: &str,
) -> Result<Map<String, Value>, JwtEs512Error> {
    let mut parts = token.split('.');
    let header = parts.next().ok_or_else(|| JwtEs512Error::Malformed("缺少 header".into()))?;
    let payload = parts.next().ok_or_else(|| JwtEs512Error::Malformed("缺少 payload".into()))?;
    let signature = parts
        .next()
        .ok_or_else(|| JwtEs512Error::Malformed("缺少 signature".into()))?;
    if parts.next().is_some() {
        return Err(JwtEs512Error::Malformed("多于三段".into()));
    }

    let header_bytes = URL_SAFE_NO_PAD
        .decode(header)
        .map_err(|e| JwtEs512Error::Malformed(format!("header base64 无效: {e}")))?;
    if header_bytes != JWS_HEADER.as_bytes() {
        return Err(JwtEs512Error::BadHeader);
    }

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|e| JwtEs512Error::Malformed(format!("signature base64 无效: {e}")))?;
    if sig_bytes.len() != SIGNATURE_LEN {
        return Err(JwtEs512Error::BadSignature);
    }
    let sig = Signature::from_slice(&sig_bytes).map_err(|_| JwtEs512Error::BadSignature)?;

    let signing_input = format!("{header}.{payload}");
    key.verify(signing_input.as_bytes(), &sig)
        .map_err(|_| JwtEs512Error::BadSignature)?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|e| JwtEs512Error::Malformed(format!("payload base64 无效: {e}")))?;
    let value: Value = serde_json::from_slice(&payload_bytes)
        .map_err(|e| JwtEs512Error::Malformed(format!("payload JSON 无效: {e}")))?;
    let claims = value
        .as_object()
        .ok_or_else(|| JwtEs512Error::Malformed("payload 不是 JSON 对象".into()))?
        .clone();

    let now = now_secs();
    let exp = claim_i64(&claims, "exp")?;
    if now >= exp {
        return Err(JwtEs512Error::Expired);
    }
    if let Some(nbf) = claims.get("nbf") {
        let nbf = nbf
            .as_i64()
            .ok_or_else(|| JwtEs512Error::Malformed("nbf 不是整数".into()))?;
        if now < nbf {
            return Err(JwtEs512Error::NotYetValid);
        }
    }
    let aud = claims
        .get("aud")
        .and_then(Value::as_str)
        .ok_or_else(|| JwtEs512Error::MissingClaim("aud".into()))?;
    if aud != expected_aud {
        return Err(JwtEs512Error::BadAudience);
    }
    let typ = claims
        .get("typ")
        .and_then(Value::as_str)
        .ok_or_else(|| JwtEs512Error::MissingClaim("typ".into()))?;
    if typ != expected_typ {
        return Err(JwtEs512Error::BadType {
            expected: expected_typ.into(),
            actual: typ.into(),
        });
    }

    Ok(claims)
}

/// 取整数型 claim，`jti`/`sub` 这类字符串另由调用方处理。
fn claim_i64(claims: &Map<String, Value>, name: &str) -> Result<i64, JwtEs512Error> {
    claims
        .get(name)
        .and_then(Value::as_i64)
        .ok_or_else(|| JwtEs512Error::MissingClaim(name.into()))
}

/// 取字符串型 claim，便于调用方拿 `jti` / `sub`。
pub fn claim_str<'a>(claims: &'a Map<String, Value>, name: &str) -> Result<&'a str, JwtEs512Error> {
    claims
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| JwtEs512Error::MissingClaim(name.into()))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// # 生成 nonce
///
/// 纳秒时间戳 + 进程号 + 进程内原子序号，避免同一进程同一纳秒重复。
pub fn new_nonce() -> String {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{ns:x}-{:x}-{seq:x}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PEM: &str = "-----BEGIN PRIVATE KEY-----\n\
    MIHuAgEAMBAGByqGSM49AgEGBSuBBAAjBIHWMIHTAgEBBEIBdgzct0LuYWgUiPNm\n\
    ztbadxQvHX5Hi8QAcM1XxNId6PMsWbFdyi6PYSrB3kv6O6wyLflyOMItEKh6qbd4\n\
    Qnix2qShgYkDgYYABAB1kfDDdH9kGWqmCYA7eJuPBKUIn5Q3jvT3s740tIaqBCft\n\
    7PfCV0L1EbQhT47xYdKw+mxA60lg4vKe03Ftj2uomgE8HeKu6MbUkqFdBNk4Y9ad\n\
    p0Z87KuO9yiDBvwvBopgRWylYFY7ZCSH2Mj3xeMMgiWtnxSXH90/6apxi/ZxCzpG\n\
    0w==\n\
    -----END PRIVATE KEY-----\n";

    fn sample_claims() -> Value {
        let now = now_secs();
        serde_json::json!({
            "sub": "1024",
            "jti": "99",
            "typ": "access",
            "aud": "admAuth",
            "iat": now,
            "nbf": now - 60,
            "exp": now + 1800,
        })
    }

    #[test]
    fn sign_and_verify_roundtrip() {
        let key = load_signing_key(TEST_PEM).unwrap();
        let pem = public_key_pem(&key).unwrap();
        let verifying = load_verifying_key(&pem).unwrap();
        let claims = sample_claims();

        let token = sign(&claims, &key).unwrap();
        assert_eq!(token.split('.').count(), 3);

        let got = verify(&token, &verifying, "admAuth", "access").unwrap();
        assert_eq!(claim_str(&got, "sub").unwrap(), "1024");
        assert_eq!(claim_str(&got, "jti").unwrap(), "99");
    }

    #[test]
    fn tampered_token_rejected() {
        let key = load_signing_key(TEST_PEM).unwrap();
        let verifying = load_verifying_key(&public_key_pem(&key).unwrap()).unwrap();
        let token = sign(&sample_claims(), &key).unwrap();
        let mut chars: Vec<char> = token.chars().collect();
        let i = token.rfind('.').unwrap() - 1;
        chars[i] = if chars[i] == 'A' { 'B' } else { 'A' };
        let tampered: String = chars.into_iter().collect();

        assert_eq!(verify(&tampered, &verifying, "admAuth", "access"), Err(JwtEs512Error::BadSignature));
    }

    #[test]
    fn wrong_audience_and_type_rejected() {
        let key = load_signing_key(TEST_PEM).unwrap();
        let verifying = load_verifying_key(&public_key_pem(&key).unwrap()).unwrap();
        let token = sign(&sample_claims(), &key).unwrap();

        assert_eq!(verify(&token, &verifying, "other", "access"), Err(JwtEs512Error::BadAudience));
        assert!(matches!(verify(&token, &verifying, "admAuth", "refresh"), Err(JwtEs512Error::BadType { .. })));
    }

    #[test]
    fn expired_token_rejected() {
        let key = load_signing_key(TEST_PEM).unwrap();
        let verifying = load_verifying_key(&public_key_pem(&key).unwrap()).unwrap();
        let mut claims = sample_claims();
        claims["exp"] = serde_json::json!(now_secs() - 1);
        let token = sign(&claims, &key).unwrap();

        assert_eq!(verify(&token, &verifying, "admAuth", "access"), Err(JwtEs512Error::Expired));
    }
}
