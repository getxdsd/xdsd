//! 密文的对称加解密（`secrets` 表载荷加密）。
//!
//! 选型：XChaCha20-Poly1305。24 字节随机 nonce 免去短 nonce 的碰撞概率管理，
//! 纯软件实现不依赖硬件指令。密文布局：`nonce(24B) ‖ ciphertext ‖ tag(16B)`。
//!
//! 密钥版本标识 `key_id` = sha256(密钥 32 字节) 前 8 hex：可公开的派生值（sha256
//! 单向，不泄露密钥），落库进 `secrets.key_id` 列。解密时与当前密钥的派生值
//! 比对，不一致即密钥不匹配，fail closed。

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit, OsRng};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use sha2::{Digest, Sha256};

/// nonce 宽度（XChaCha20 的 24 字节）
const NONCE_LEN: usize = 24;

/// AEAD 认证标签长度
const TAG_LEN: usize = 16;

/// 密钥字节长度（XChaCha20-Poly1305 密钥 = 32 字节）
const KEY_LEN: usize = 32;

/// key_id 取 sha256 摘要的前 4 字节 → 8 hex
const KEY_ID_BYTES: usize = 4;

/// 密钥格式错误提示（hex / base64 两条解析分支共用；带生成命令，便于就地照做）
const KEY_FORMAT_HINT: &str =
    "密文加密密钥应为 64 位 hex 或 base64（解码后 32 字节；生成：openssl rand -hex 32）";

/// 主密钥材料（32 字节原始值 + 派生的版本标识）。
///
/// `raw` 绝不落盘、不进日志；`key_id` 是可公开的派生标识。
#[derive(Clone)]
pub struct SecretKey {
    raw: [u8; KEY_LEN],
    /// sha256(raw) 前 8 hex：密钥版本标识，落库进 `secrets.key_id`
    key_id: String,
}

impl std::fmt::Debug for SecretKey {
    /// 密钥不进日志：Debug 只给派生标识
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretKey")
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl SecretKey {
    /// 解析交付形态的密钥：64 位 hex 或 base64，解码后必须恰为 32 字节。
    ///
    /// 空白输入在这里就是错误（「未配置」由调用方读环境变量时判定为 `None`，
    /// 两态不混）。
    pub fn parse(delivered: &str) -> Result<Self> {
        let delivered = delivered.trim();
        if delivered.is_empty() {
            bail!("加密密钥为空：未配置则整个功能禁用");
        }

        let raw: Vec<u8> =
            if delivered.len() == 64 && delivered.chars().all(|c| c.is_ascii_hexdigit()) {
                // 64 位 hex（大小写都收，归一成小写再解）
                let lowered = delivered.to_ascii_lowercase();
                decode_hex(&lowered).context(KEY_FORMAT_HINT)?
            } else {
                // base64：带填充（44 字符）与无填充（43 字符）两种形态都收
                use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
                STANDARD
                    .decode(delivered)
                    .or_else(|_| STANDARD_NO_PAD.decode(delivered))
                    .context(KEY_FORMAT_HINT)?
            };

        if raw.len() != KEY_LEN {
            bail!("加密密钥长度无效");
        }

        let mut bytes = [0u8; KEY_LEN];
        bytes.copy_from_slice(&raw);
        Ok(Self::from_raw(bytes))
    }

    /// 由 32 字节原始值构建（内部/测试用）
    fn from_raw(raw: [u8; KEY_LEN]) -> Self {
        let digest = Sha256::digest(raw);
        let key_id = to_hex(&digest[..KEY_ID_BYTES]);
        Self { raw, key_id }
    }

    /// 密钥版本标识：sha256(raw) 前 8 hex
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new((&self.raw).into())
    }

    /// 加密明文：返回 `nonce(24) ‖ ciphertext ‖ tag`。
    ///
    /// nonce 每次随机生成（OsRng）——同明文两次加密的密文不同（密文不可比对）。
    pub fn encrypt(&self, plaintext: &[u8]) -> Vec<u8> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        use chacha20poly1305::aead::rand_core::RngCore;
        OsRng.fill_bytes(&mut nonce_bytes);

        let nonce = XNonce::from_slice(&nonce_bytes);
        let ciphertext = self
            .cipher()
            .encrypt(nonce, plaintext)
            .expect("加密失败：内部状态错误"); // XChaCha20-Poly1305 加密对任意输入不失败（buf 由库自管）

        let mut blob = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&ciphertext);
        blob
    }

    /// 解密 `nonce ‖ ciphertext ‖ tag` 形态的载荷。
    ///
    /// 失败 = 数据损坏 / 篡改 / 密钥不对——调用方必须 fail closed，不做猜测性恢复。
    pub fn decrypt(&self, blob: &[u8]) -> Result<Vec<u8>> {
        if blob.len() < NONCE_LEN + TAG_LEN {
            bail!(
                "密文过短（{} 字节 < nonce 24 + 标签 16）：不是本格式的数据",
                blob.len()
            );
        }
        let (nonce_bytes, ciphertext) = blob.split_at(NONCE_LEN);
        let nonce = XNonce::from_slice(nonce_bytes);
        let plaintext = self
            .cipher()
            .decrypt(nonce, ciphertext)
            .map_err(|_| anyhow::anyhow!("AEAD 解密失败：数据损坏或密钥不匹配"))?;
        Ok(plaintext)
    }
}

/// hex 编码（小写）
fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// hex 解码
fn decode_hex(s: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_val(pair[0]).context("hex 非法字符")?;
        let lo = hex_val(pair[1]).context("hex 非法字符")?;
        out.push(hi << 4 | lo);
    }
    Ok(out)
}

fn hex_val(c: u8) -> Result<u8> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => bail!("非 hex 字符"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as BASE64;

    /// 32 字节测试密钥的 hex 形态
    fn key_hex(seed: u8) -> String {
        to_hex(&[seed; KEY_LEN])
    }

    #[test]
    fn parse_accepts_hex_and_base64() {
        let raw = [0x42u8; KEY_LEN];

        let by_hex = SecretKey::parse(&to_hex(&raw)).expect("hex 密钥应可解析");
        let b64 = BASE64.encode(raw);
        let by_b64 = SecretKey::parse(&b64).expect("base64 密钥应可解析");
        let b64_nopad = b64.trim_end_matches('=');
        let by_nopad = SecretKey::parse(b64_nopad).expect("无填充 base64 应可解析");

        // 三种交付形态是同一把密钥
        assert_eq!(by_hex.key_id(), by_b64.key_id());
        assert_eq!(by_hex.key_id(), by_nopad.key_id());

        // 大写 hex 也收
        let upper = to_hex(&raw).to_ascii_uppercase();
        assert_eq!(
            SecretKey::parse(&upper)
                .expect("大写 hex 应可解析")
                .key_id(),
            by_hex.key_id()
        );
    }

    #[test]
    fn parse_rejects_bad_keys() {
        // 空串 / 空白
        assert!(SecretKey::parse("").is_err());
        assert!(SecretKey::parse("   ").is_err());
        // 长度不对的 hex（32 字符 = 16 字节）
        assert!(SecretKey::parse(&to_hex(&[1u8; 16])).is_err());
        // 长度不对的 base64（16 字节）
        assert!(SecretKey::parse(&BASE64.encode([1u8; 16])).is_err());
        // 非法字符
        assert!(SecretKey::parse("zzzz-not-a-key!").is_err());
        // 64 字符但非 hex
        assert!(SecretKey::parse(&"g".repeat(64)).is_err());
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let key = SecretKey::parse(&key_hex(7)).expect("合法密钥");
        for plaintext in [&b""[..], b"pg://user:pass@host/db", &[0u8, 255, 1, 2][..]] {
            let blob = key.encrypt(plaintext);
            let back = key.decrypt(&blob).expect("round-trip 应成功");
            assert_eq!(back, plaintext);
        }
    }

    #[test]
    fn nonce_is_random_per_encryption() {
        let key = SecretKey::parse(&key_hex(7)).expect("合法密钥");
        let a = key.encrypt(b"same plaintext");
        let b = key.encrypt(b"same plaintext");
        // 随机 nonce → 两次密文不同（密文不可比对）
        assert_ne!(a, b);
        // 但解密都得到同一明文
        assert_eq!(key.decrypt(&a).unwrap(), b"same plaintext");
        assert_eq!(key.decrypt(&b).unwrap(), b"same plaintext");
    }

    #[test]
    fn decrypt_rejects_wrong_key_and_tamper() {
        let key_a = SecretKey::parse(&key_hex(1)).expect("合法密钥 A");
        let key_b = SecretKey::parse(&key_hex(2)).expect("合法密钥 B");

        let blob = key_a.encrypt(b"secret payload");
        // 错误密钥 → 解密失败（fail closed 的根）
        assert!(key_b.decrypt(&blob).is_err());

        // 篡改密文任意一位 → 失败
        let mut tampered = blob.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(key_a.decrypt(&tampered).is_err());

        // 篡改 nonce → 失败
        let mut tampered = blob.clone();
        tampered[0] ^= 0x01;
        assert!(key_a.decrypt(&tampered).is_err());

        // 过短数据 → 失败（明确报错，不是 panic）
        assert!(key_a.decrypt(&[0u8; 10]).is_err());
        assert!(key_a.decrypt(&[]).is_err());
    }

    #[test]
    fn key_id_is_deterministic_and_key_sensitive() {
        // 同密钥 → 同派生值（多副本天然对齐）
        assert_eq!(
            SecretKey::parse(&key_hex(3)).unwrap().key_id(),
            SecretKey::parse(&key_hex(3)).unwrap().key_id()
        );
        // 不同密钥 → 不同派生值（sha256 前 4 字节，碰撞概率 ~2⁻³² 可忽略）
        assert_ne!(
            SecretKey::parse(&key_hex(3)).unwrap().key_id(),
            SecretKey::parse(&key_hex(4)).unwrap().key_id()
        );
        // 8 hex 宽度
        let id = SecretKey::parse(&key_hex(3)).unwrap().key_id().to_string();
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn debug_hides_raw_key() {
        let key = SecretKey::parse(&key_hex(9)).expect("合法密钥");
        let debug = format!("{key:?}");
        // 密钥原始 hex 绝不出现在 Debug 输出
        assert!(!debug.contains(&key_hex(9)));
        // 派生标识可见
        assert!(debug.contains(key.key_id()));
    }
}
