//! 基于时间的一次性口令（RFC 6238）。
//!
//! 这里只有纯计算：种子怎么来、存在哪、错误怎么报，都不归这一层管。
//! 参数按 RFC 的默认值钉死——**6 位、30 秒、SHA-256**，同时写进 `otpauth://`
//! 的 `algorithm` 参数，扫描端按 URL 里的声明算。改这几个值等于让所有已绑定的
//! 手机对不上，所以它们是常量而不是配置项。
//!
//! 用 SHA-256 而不是 RFC 的示例算法 SHA-1：哈希依赖只留 `sha2` 一个，且
//! Authenticator 一律按 URL 里的 `algorithm` 选择算法，不需要额外的兼容分支。
//!
//! 校验时容忍前后各一个时间步（共 90 秒）：手机与服务器的时钟总会差几秒，
//! 不容忍就会收到「刚生成的码提示错误」这种最难解释的报障。

use hmac::{Hmac, Mac};
use sha2::Sha256;

/// 验证码位数。
pub const DIGITS: u32 = 6;
/// 时间步长（秒）。
pub const STEP_SECS: i64 = 30;
/// 校验时向前后各放宽多少个时间步。
pub const SKEW_STEPS: i64 = 1;

type HmacSha256 = Hmac<Sha256>;

/// 种子长度（字节）。160 位是 RFC 4226 的推荐值，也是各 Authenticator 的通行长度。
pub const SECRET_BYTES: usize = 20;

/// 恢复码字符集：Crockford base32，去掉 I / L / O / U 四个易混字符。
const RECOVERY_ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// 一组恢复码的字符数。
///
/// 16 个 Crockford 字符 = 80 位熵。**这个位数是安全参数不是审美**：10 位只有 50 位熵，
/// 库一旦外泄（dump、备份、只读从库），拿 GPU 几小时就能把没用过的码全部还原出来——
/// 而恢复码等效于第二因子。既然这些码从来没人手抄、都是复制粘贴，长度就没必要省。
pub const RECOVERY_CODE_CHARS: usize = 16;
/// 一次生成多少个恢复码。
pub const RECOVERY_CODE_COUNT: usize = 10;

/// 某个时刻属于哪个时间步。
pub fn step_at(unix_secs: i64) -> i64 {
    unix_secs.div_euclid(STEP_SECS)
}

/// 算指定时间步的验证码。
pub fn code_for_step(secret: &[u8], step: i64) -> String {
    format!(
        "{:0width$}",
        hotp(secret, step as u64, DIGITS),
        width = DIGITS as usize
    )
}

/// 校验一个码，命中时返回它对应的时间步。
///
/// 返回 step 而不是 bool 是为了配合「同一个码不许用第二次」：调用方把它与
/// `last_step` 比对，比 `last_step` 大才接受。
pub fn match_step(secret: &[u8], code: &str, now_secs: i64) -> Option<i64> {
    let code = code.trim();
    if code.len() != DIGITS as usize || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let now = step_at(now_secs);
    (-SKEW_STEPS..=SKEW_STEPS)
        .map(|offset| now + offset)
        .find(|step| constant_time_eq(code.as_bytes(), code_for_step(secret, *step).as_bytes()))
}

/// RFC 4226 的 HOTP：HMAC-SHA256 + 动态截断。
fn hotp(secret: &[u8], counter: u64, digits: u32) -> u32 {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC 接受任意长度密钥");
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = (digest[digest.len() - 1] & 0x0f) as usize;
    let binary = u32::from_be_bytes([
        digest[offset],
        digest[offset + 1],
        digest[offset + 2],
        digest[offset + 3],
    ]) & 0x7fff_ffff;
    binary % 10_u32.pow(digits)
}

/// 种子 → base32（大写、无填充），用于给用户手抄与生成二维码。
pub fn encode_secret(secret: &[u8]) -> String {
    data_encoding::BASE32_NOPAD.encode(secret)
}

/// base32 → 种子。只接受我们自己的输出形态（大小写不敏感、忽略空白与 `=`）。
pub fn decode_secret(text: &str) -> Option<Vec<u8>> {
    let cleaned: String = text
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '=')
        .map(|ch| ch.to_ascii_uppercase())
        .collect();
    data_encoding::BASE32_NOPAD.decode(cleaned.as_bytes()).ok()
}

/// `otpauth://` 地址：Authenticator 扫这个串就能录入。
///
/// `issuer` 是展示给用户看的站名，`account` 是账号标识（邮箱）。两个都要百分号编码，
/// 否则邮箱里的 `@` 与站名里的空格会被某些实现截断。
pub fn otpauth_uri(issuer: &str, account: &str, secret_base32: &str) -> String {
    format!(
        "otpauth://totp/{}:{}?secret={}&issuer={}&algorithm=SHA256&digits={DIGITS}&period={STEP_SECS}",
        encode_component(issuer),
        encode_component(account),
        secret_base32,
        encode_component(issuer),
    )
}

/// 百分号编码：只保留 RFC 3986 的 unreserved 字符。
fn encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 归一化用户输入的恢复码：忽略大小写、空格与连字符。
///
/// 归一化之后只保留字符集内的字符，长度必须刚好；不合格返回 `None`，
/// 让调用方按「码不对」处理，而不是拿它去查库。
pub fn normalize_recovery_code(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '-' && *ch != '_')
        .map(|ch| ch.to_ascii_uppercase())
        .collect();
    (cleaned.len() == RECOVERY_CODE_CHARS
        && cleaned
            .bytes()
            .all(|byte| RECOVERY_ALPHABET.contains(&byte)))
    .then_some(cleaned)
}

/// 恢复码的展示形态：4 个一组，组间加连字符（`XXXX-XXXX-XXXX-XXXX`）。
///
/// 分组只为「眼睛能对齐」——报障时用户念一串 16 位字符，没有分组几乎没法核对。
pub fn format_recovery_code(normalized: &str) -> String {
    normalized
        .as_bytes()
        .chunks(4)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("-")
}

/// 随机字节 → 恢复码。随机源由调用方给（这一层不碰系统熵）。
pub fn recovery_code_from_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| RECOVERY_ALPHABET[*byte as usize % RECOVERY_ALPHABET.len()] as char)
        .collect()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6238 附录 B 的测试向量（SHA-256，8 位）。种子是 32 字节的 ASCII "12345678901234567890123456789012"。
    #[test]
    fn matches_rfc6238_vectors() {
        let secret = b"12345678901234567890123456789012";
        for (unix, expected) in [
            (59_i64, 46_119_246_u32),
            (1_111_111_109, 68_084_774),
            (1_111_111_111, 67_062_674),
            (1_234_567_890, 91_819_424),
            (2_000_000_000, 90_698_825),
            (20_000_000_000, 77_737_706),
        ] {
            assert_eq!(
                hotp(secret, (unix / 30) as u64, 8),
                expected,
                "T={unix} 的 8 位码应与 RFC 一致"
            );
        }
    }

    /// 6 位码就是同一个 HOTP 结果取模，校验必须认当前位置 ±1 个时间步。
    #[test]
    fn accepts_neighbouring_steps_only() {
        let secret = b"12345678901234567890";
        let now = 1_700_000_000_i64;
        let step = step_at(now);

        for offset in [-1, 0, 1] {
            let code = code_for_step(secret, step + offset);
            assert_eq!(
                match_step(secret, &code, now),
                Some(step + offset),
                "偏移 {offset} 个时间步的码应当被接受，并回报它自己的 step"
            );
        }

        for offset in [-2, 2, 10] {
            let code = code_for_step(secret, step + offset);
            assert_eq!(
                match_step(secret, &code, now),
                None,
                "偏移 {offset} 个时间步超出了容忍范围"
            );
        }

        // 位数不对、带字母、空串都不该被当成码
        assert_eq!(match_step(secret, "12345", now), None);
        assert_eq!(match_step(secret, "1234567", now), None);
        assert_eq!(match_step(secret, "12345a", now), None);
        assert_eq!(match_step(secret, "", now), None);
    }

    /// base32 往返：二维码与手抄用的都是这一份，解回来必须一模一样。
    #[test]
    fn secret_survives_base32_roundtrip() {
        let secret: Vec<u8> = (0..SECRET_BYTES as u8)
            .map(|byte| byte.wrapping_mul(7))
            .collect();
        let encoded = encode_secret(&secret);
        assert_eq!(encoded.len(), 32, "20 字节 = 32 个 base32 字符");
        assert!(
            encoded
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit())
        );
        assert_eq!(decode_secret(&encoded).as_deref(), Some(secret.as_slice()));
        // 小写、带空格、带填充都要能收
        let messy = format!(" {} ", encoded.to_lowercase());
        assert_eq!(decode_secret(&messy).as_deref(), Some(secret.as_slice()));
        // 非法字符要拒绝，别把它当成种子
        assert_eq!(decode_secret("not base32!"), None);
    }

    #[test]
    fn otpauth_uri_encodes_issuer_and_account() {
        let uri = otpauth_uri("xdsd 控制台", "ops@example.com", "ABCDEF");
        assert!(uri.starts_with("otpauth://totp/"));
        assert!(uri.contains("%20"), "站名里的空格要编码");
        assert!(uri.contains("%40"), "账号里的 @ 要编码");
        assert!(uri.contains("secret=ABCDEF"));
        assert!(uri.contains("algorithm=SHA256"), "扫描端按 URL 声明选算法");
        assert!(uri.contains("digits=6"));
        assert!(uri.contains("period=30"));
        assert!(uri.contains("issuer="));
    }

    #[test]
    fn recovery_codes_are_normalized_and_formatted() {
        // L / I / O / U 不在字符集里，测试串也要避开
        assert_eq!(
            normalize_recovery_code("abcd-efgh-jkmn-pqrs").as_deref(),
            Some("ABCDEFGHJKMNPQRS")
        );
        assert_eq!(
            normalize_recovery_code(" ABCD EFGH JKMN PQRS ").as_deref(),
            Some("ABCDEFGHJKMNPQRS")
        );
        // I / L / O / U 是刻意排除的易混字符
        assert_eq!(normalize_recovery_code("ABCDEFGHJKLMNPQR"), None);
        // 长度不对（旧的 10 位形态不再收）
        assert_eq!(normalize_recovery_code("ABCDEFGHJK"), None);
        assert_eq!(
            format_recovery_code("ABCDEFGHJKMNPQRS"),
            "ABCD-EFGH-JKMN-PQRS"
        );
    }

    #[test]
    fn recovery_code_generation_uses_alphabet() {
        let bytes: Vec<u8> = (0..RECOVERY_CODE_CHARS as u8).collect();
        let code = recovery_code_from_bytes(&bytes);
        assert_eq!(code.len(), RECOVERY_CODE_CHARS);
        assert!(normalize_recovery_code(&code).is_some());
    }
}
