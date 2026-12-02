//! 账号、口令与会话令牌。

use argon2::password_hash::PasswordHash;
use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, TransactionTrait};
use sha2::{Digest, Sha256};
use std::fmt;

use crate::audit;
use xdsd_core::dto::SettingValue;

/// 访问令牌默认有效期（小时）：不申请「保持登录」时用它，到期重登。
pub const SESSION_TTL_HOURS: u64 = 12;
/// 可以申请的最长「保持登录」天数，同时也是 `session` 类令牌的硬上限。
pub const KEEP_SIGNED_DAYS: u64 = 7;
/// CI 长期令牌的硬上限。
pub const CI_TOKEN_MAX_DAYS: u64 = 90;

/// 会话有效期：`keep_days = 0` 用默认时长，其余按天数。
///
/// 上限校验在调用方（handler）做，这里不截断；`issue_token` 里另有一道 cap 兜底，
/// 防止绕过 handler 直接调用。
pub fn session_ttl(keep_days: u64) -> std::time::Duration {
    if keep_days == 0 {
        std::time::Duration::from_secs(SESSION_TTL_HOURS * 3_600)
    } else {
        std::time::Duration::from_secs(keep_days * 86_400)
    }
}

#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    /// 邮箱已被占用。
    DuplicateEmail,
    /// 昵称已被占用（按小写比较）。
    DuplicateNickname,
    /// 邮箱或口令不合规（口令最短 8 位）。
    Invalid(Invalid),
    /// 口令哈希生成/校验失败（属于内部错误，不对外暴露细节）。
    Hash,
    /// 自助改口令时「当前口令」不对。与 [`Error::Invalid`] 分开：错的是凭证不是格式。
    WrongPassword,
    /// 账号不存在。
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalid {
    Email,
    Nickname,
    Password,
    /// 新口令与当前口令相同（改了个寂寞，也说明用户以为改成功了）。
    PasswordUnchanged,
    /// 网段写法不合法（`a.b.c.d/nn` 或裸 IP）。
    Cidr,
    /// 语言不在支持清单里。
    Language,
    /// 偏好项的取值类型不对（如把布尔项写成字符串）。
    SettingType,
    /// 不认识的偏好项。
    UnknownSetting,
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Email => write!(f, "邮箱不合规"),
            Self::Nickname => write!(f, "昵称不合规"),
            Self::Password => write!(f, "口令不合规（至少 8 位）"),
            Self::PasswordUnchanged => write!(f, "新口令与当前口令不可相同"),
            Self::Cidr => write!(f, "网段不合规（写成 a.b.c.d/nn 或裸 IP）"),
            Self::Language => write!(f, "语言不支持"),
            Self::SettingType => write!(f, "偏好项取值类型不对"),
            Self::UnknownSetting => write!(f, "不支持的偏好项"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::DuplicateEmail => write!(f, "邮箱已存在"),
            Self::DuplicateNickname => write!(f, "昵称已存在"),
            Self::Invalid(invalid) => write!(f, "{invalid}"),
            Self::Hash => write!(f, "口令哈希失败"),
            Self::WrongPassword => write!(f, "当前口令不正确"),
            Self::NotFound => write!(f, "账号不存在"),
        }
    }
}

impl std::error::Error for Error {}

impl From<DbErr> for Error {
    fn from(err: DbErr) -> Self {
        crate::notify_db_error(&err);
        Self::Db(err)
    }
}

impl From<Invalid> for Error {
    fn from(err: Invalid) -> Self {
        Self::Invalid(err)
    }
}

/// 会话令牌明文。`Debug` 打码，防止随手 `{:?}` 把它写进日志。
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    /// 取出明文——只在「返回给调用方」这一处使用，不要进日志、不要进指标标签。
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        // 只接受 64 位十六进制：与签发格式一致，避免把别的东西当令牌去查库
        (raw.len() == 64 && raw.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| Self(raw.to_ascii_lowercase()))
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Token(<redacted>)")
    }
}

/// 账号。`email` 一律是小写规范形式；`nickname` 是可选的展示名，保留大小写。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: String,
    pub email: String,
    pub nickname: Option<String>,
}

/// 最后登录记录。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LastLogin {
    /// UTC，RFC3339
    pub at: Option<String>,
    /// 纯地址（不带掩码）
    pub ip: Option<String>,
    /// 浏览器 UA（原样存的，可能是空串）
    pub user_agent: Option<String>,
}

/// 账号列表里一行：账号视图 + 运维要看的两个状态列。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRecord {
    pub id: String,
    pub email: String,
    pub nickname: Option<String>,
    pub disabled: bool,
    /// 此刻是否处于「登录失败过多」的锁定中
    pub locked: bool,
    /// UTC，RFC3339
    pub created_at: String,
}

/// 一次成功认证的结果。
///
/// `user` 为 `None` 表示这是 **CLI 通道授权**（`kind = 'cli'`）：它不是某个人，
/// 审计 actor 记 `cli`。其余两种载体（浏览器会话、CI 令牌）都必然带账号。
#[derive(Debug, Clone)]
pub struct Authenticated {
    pub user: Option<User>,
    /// 这条凭据在 `sessions` 里的行 id。登出要撤的是**这一条**，不是这个人的全部会话。
    pub session_id: String,
    pub kind: String,
    /// UTC，RFC3339
    pub expires_at: String,
    /// 允许的来源网段；空 = 不限。只有 cli 通道会设
    pub allowed_cidrs: Vec<String>,
}

/// 口令最短长度。8 位是下限，不在这里做复杂度规训（那是策略不是校验）。
const MIN_PASSWORD_LEN: usize = 8;
/// 邮箱整体长度上限（RFC 5321 的路径上限）。
const MAX_EMAIL_LEN: usize = 254;
/// 昵称长度上限（按字符数，不是字节数——中文一个字算一个）。
const MAX_NICKNAME_CHARS: usize = 32;

/// 归一化并校验邮箱：去首尾空白、转小写，校验失败返回 `None`。
///
/// 唯一性是 `citext` 保证的，这里转小写只为**展示稳定**（响应里不出现忽大忽小的邮箱）。
/// 只做「能定位到一个账号」所需的校验，不做 RFC 5322 全量语法（那套能放过一堆
/// 投递不了的地址）。明确要求：单个 `@`、本地部分非空且 ≤ 64、域名至少一个点
/// 且每段非空、无非 ASCII 与空白。
pub fn normalize_email(raw: &str) -> Option<String> {
    let email = raw.trim().to_ascii_lowercase();
    if email.is_empty() || email.len() > MAX_EMAIL_LEN {
        return None;
    }

    let (local, domain) = email.split_once('@')?;
    if local.is_empty() || local.len() > 64 || domain.contains('@') {
        return None;
    }
    if !local.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'%' | b'+' | b'-')
    }) {
        return None;
    }
    if !domain
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    {
        return None;
    }
    if !domain.contains('.') {
        return None;
    }
    if !domain
        .split('.')
        .all(|label| !label.is_empty() && label.len() <= 63)
    {
        return None;
    }
    Some(email)
}

/// 归一化并校验昵称：去首尾空白，保留大小写与内部空格。
///
/// 返回 `Ok(None)` 表示「留空 / 不设昵称」（空串与纯空白都算），
/// `Ok(Some(_))` 是可直接入库的展示名，`Err` 是不合规（超长或含控制字符）。
pub fn normalize_nickname(raw: &str) -> Result<Option<String>, Invalid> {
    let nickname = raw.trim();
    if nickname.is_empty() {
        return Ok(None);
    }
    if nickname.chars().count() > MAX_NICKNAME_CHARS || nickname.chars().any(char::is_control) {
        return Err(Invalid::Nickname);
    }
    Ok(Some(nickname.to_string()))
}

fn validate_password(password: &str) -> bool {
    password.len() >= MIN_PASSWORD_LEN
}

pub(crate) fn hash_password(password: &str) -> Result<String, Error> {
    let salt = argon2::password_hash::SaltString::generate(&mut OsRngAdapter);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|_| Error::Hash)
}

pub(crate) fn verify_password(password: &str, phc: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(phc) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// argon2 的 `SaltString::generate` 需要一个 `CryptoRngCore`；
/// 直接用 `getrandom` 填盐，避免为一次取盐再引一套 rand 版本。
struct OsRngAdapter;

impl argon2::password_hash::rand_core::RngCore for OsRngAdapter {
    fn next_u32(&mut self) -> u32 {
        let mut bytes = [0u8; 4];
        getrandom::fill(&mut bytes).expect("系统随机源不可用");
        u32::from_le_bytes(bytes)
    }

    fn next_u64(&mut self) -> u64 {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).expect("系统随机源不可用");
        u64::from_le_bytes(bytes)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        getrandom::fill(dest).expect("系统随机源不可用");
    }

    fn try_fill_bytes(
        &mut self,
        dest: &mut [u8],
    ) -> Result<(), argon2::password_hash::rand_core::Error> {
        // 系统随机源失败没有可恢复路径：与 `fill_bytes` 一致，直接终止
        self.fill_bytes(dest);
        Ok(())
    }
}

impl argon2::password_hash::rand_core::CryptoRng for OsRngAdapter {}

/// 生成令牌明文：32 字节 CSPRNG，十六进制表示。
fn new_token() -> Token {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("系统随机源不可用");
    let mut hex = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Token(hex)
}

fn token_hash(token: &Token) -> Vec<u8> {
    Sha256::digest(token.0.as_bytes()).to_vec()
}

/// 库里是否已有账号。
///
/// 服务启动时用它决定要不要提示「还没有账号」。注意这里**只读不建**：
/// 启动过程绝不创建账号，否则等于「谁能启动进程谁就是管理员」。
pub async fn has_users(db: &DatabaseConnection) -> Result<bool, Error> {
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        r#"SELECT EXISTS (SELECT 1 FROM "xdsd"."users") AS "exists""#,
    );
    let row = db
        .query_one_raw(stmt)
        .await?
        .ok_or_else(|| Error::Db(DbErr::RecordNotFound("EXISTS 应总有结果".into())))?;
    row.try_get::<bool>("", "exists").map_err(Error::Db)
}

/// 建账号。口令立即哈希，明文不落任何地方。
///
/// 邮箱先归一化再入库：`Admin@Example.COM` 与 `admin@example.com` 是同一个账号。
/// 昵称可选（`None` 或空串都表示不设），只去首尾空白、保留大小写；唯一性由数据库按小写保证。
pub async fn create_user(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    email: &str,
    nickname: Option<&str>,
    password: &str,
) -> Result<UserRecord, Error> {
    let Some(email) = normalize_email(email) else {
        return Err(Error::Invalid(Invalid::Email));
    };
    // `None` 与空串都落到「不设昵称」
    let nickname = match nickname {
        None => None,
        Some(raw) => normalize_nickname(raw)?,
    };
    if !validate_password(password) {
        return Err(Error::Invalid(Invalid::Password));
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."users" ("email", "nickname", "password_hash")
           VALUES ($1::citext, $2::citext, $3)
           RETURNING "id"::text AS "id", "email", "nickname", "disabled",
                     to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at""#,
        [
            email.into(),
            nickname.into(),
            hash_password(password)?.into(),
        ],
    );

    let txn = db.begin().await?;
    // 引导锁：把「第一个账号要不要给管理员」的判断串行化。没有它，
    // 两个并发建号会都看到「还没有系统级绑定」，于是都成为管理员。
    let lock = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT pg_advisory_xact_lock($1)"#,
        [crate::rbac::BOOTSTRAP_LOCK_KEY.into()],
    );
    txn.execute_raw(lock).await?;

    let created = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => Ok(UserRecord {
            id: row.try_get("", "id").map_err(Error::Db)?,
            email: row.try_get("", "email").map_err(Error::Db)?,
            nickname: row.try_get("", "nickname").map_err(Error::Db)?,
            disabled: row.try_get("", "disabled").map_err(Error::Db)?,
            // 刚建的号不可能处于锁定中（锁定只由登录失败触发）
            locked: false,
            created_at: row.try_get("", "created_at").map_err(Error::Db)?,
        }),
        Ok(None) => Err(Error::Db(DbErr::RecordNotInserted)),
        // 两个唯一键要分开报：邮箱冲突与昵称冲突对调用方是不同的处理
        Err(err) if violates(&err, "users_nickname_key") => Err(Error::DuplicateNickname),
        Err(err) if is_unique_violation(&err) => Err(Error::DuplicateEmail),
        Err(err) => Err(Error::Db(err)),
    }?;

    // 空库时第一个账号直接拿到系统级管理员：否则没有人能建空间、也没有人能
    // 给别人授权，整个系统锁死。之后建号一律不带角色，由管理员显式授予。
    // 管理员是 `roles` 表里的内置角色（`key = 'admin'`，`namespace_id IS NULL`）。
    let bootstrap = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."role_bindings" ("user_id", "namespace_id", "role_id")
           SELECT $1::uuid, NULL, r."id"
             FROM "xdsd"."roles" r
            WHERE r."namespace_id" IS NULL AND r."key" = $2::citext
              AND NOT EXISTS (
                    SELECT 1 FROM "xdsd"."role_bindings" WHERE "namespace_id" IS NULL
              )"#,
        [created.id.clone().into(), "admin".into()],
    );
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: None,
            action: audit::action::USER_CREATE,
            resource_type: audit::resource::USER,
            resource_key: created.id.clone(),
            old_value: None,
            new_value: Some(
                serde_json::json!({
                    "email": created.email,
                    "nickname": created.nickname,
                })
                .to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;

    let became_admin = txn.execute_raw(bootstrap).await?.rows_affected() > 0;
    if became_admin {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: None,
                action: audit::action::ROLE_GRANT,
                resource_type: audit::resource::BINDING,
                resource_key: format!("{}:admin", crate::rbac::SYSTEM_DOMAIN),
                old_value: None,
                new_value: Some(
                    serde_json::json!({ "userId": created.id, "role": "admin", "scope": "system" })
                        .to_string(),
                ),
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(created)
}

/// 一次口令校验的三种结局。
///
/// 之所以不是 `Option<User>`：`None` 把「口令错」与「锁定了」混成一种，
/// 而这两件事对调用方的处理完全不同（401 还是 423），也决定失败计数往哪儿记。
#[derive(Debug, Clone)]
pub enum LoginOutcome {
    Ok(User),
    /// 口令不对、账号不存在、账号被禁用——对外一律同一句话，不给枚举留信号。
    Invalid,
    /// 失败次数到顶，账号处于锁定中；`retry_secs` 是剩余秒数。
    Locked {
        retry_secs: i64,
    },
}

/// 校验口令，并按结果记账。账号不存在时也跑一次 argon2（对固定的假哈希），
/// 让「账号不存在」与「口令错误」在耗时上不可区分。
///
/// 失败计数与锁定走 [`crate::login_lock`]：口令错、验证码错共用同一个阈值。
/// 锁定期间**不校验口令**——否则锁住的只是结果，CPU 照样被每次尝试吃掉。
pub async fn login(
    db: &DatabaseConnection,
    email: &str,
    password: &str,
) -> Result<LoginOutcome, Error> {
    const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$3fVAl0KZ3Bq0gVYf3nM0G0dY1F9WfJ8oQ0m7J0m0Z0M";

    // 格式不合法的输入不必查库，但也要跑一次校验保持耗时一致
    let Some(email) = normalize_email(email) else {
        let _ = verify_password(password, DUMMY_HASH);
        return Ok(LoginOutcome::Invalid);
    };

    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "email", "nickname", "password_hash", "disabled"
             FROM "xdsd"."users" WHERE "email" = $1::citext"#,
        [email.into()],
    );
    let row = db.query_one_raw(stmt).await?;

    let Some(row) = row else {
        let _ = verify_password(password, DUMMY_HASH);
        return Ok(LoginOutcome::Invalid);
    };
    let id: String = row.try_get("", "id").map_err(Error::Db)?;

    // 先看锁：锁着就直接回，连 argon2 都不跑
    if let Some(locked) = crate::login_lock::check(db, &id).await? {
        return Ok(LoginOutcome::Locked {
            retry_secs: locked.retry_secs,
        });
    }

    let phc: String = row.try_get("", "password_hash").map_err(Error::Db)?;
    let disabled: bool = row.try_get("", "disabled").map_err(Error::Db)?;
    let matched = verify_password(password, &phc);
    if !matched || disabled {
        // 禁用账号不记账：它失败与口令无关，计数只会让管理员在解锁时莫名其妙
        if !disabled && let Some(locked) = crate::login_lock::record_failure(db, &id).await? {
            return Ok(LoginOutcome::Locked {
                retry_secs: locked.retry_secs,
            });
        }
        return Ok(LoginOutcome::Invalid);
    }

    // 登录成功即清零。写失败不影响结论——这只是风控状态
    if let Err(err) = crate::login_lock::clear(db, &id).await {
        tracing::warn!(error = %err, "清除登录失败计数失败");
    }
    Ok(LoginOutcome::Ok(User {
        id,
        email: row.try_get("", "email").map_err(Error::Db)?,
        nickname: row.try_get("", "nickname").map_err(Error::Db)?,
    }))
}

/// 校验本人的当前口令。
///
/// 给「已经登录、但这一步要再确认是本人」的自助操作当前置：解绑两步验证、
/// 重新生成恢复码。会话被借用的场景下，会话本身证明不了什么。
pub async fn check_password(
    db: &DatabaseConnection,
    user_id: &str,
    password: &str,
) -> Result<bool, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "password_hash" FROM "xdsd"."users" WHERE "id" = $1::uuid"#,
        [user_id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(false);
    };
    let phc: String = row.try_get("", "password_hash").map_err(Error::Db)?;
    Ok(verify_password(password, &phc))
}

/// 查「上一次登录」：同一账号里**早于当前会话**的最近一条记录。
///
/// 两个边界都要卡住，否则会答错：
/// - **排除当前会话**（否则答成「本次」）；
/// - **只看更早的**（否则同一个账号开了新会话之后，老会话的「上次登录」会变成未来
///   的那次登录，时间线倒着走）。
///
/// 只算真人登录（`session` / `ci` 都由邮箱+口令换出来），排除 `cli` 那种机器凭据；
/// 已吊销的记录照样算——它确实发生过一次登录。
pub async fn last_login(
    db: &DatabaseConnection,
    user_id: &str,
    current_session_id: &str,
) -> Result<LastLogin, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at",
                  host("client_ip") AS "client_ip", "user_agent"
             FROM "xdsd"."sessions"
            WHERE "user_id" = $1::uuid
              AND "id" <> $2::uuid
              AND "kind" IN ('session', 'ci')
              AND "created_at" < (SELECT "created_at" FROM "xdsd"."sessions" WHERE "id" = $2::uuid)
            ORDER BY "created_at" DESC, "id" DESC
            LIMIT 1"#,
        [user_id.into(), current_session_id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(LastLogin::default());
    };
    Ok(LastLogin {
        at: row.try_get("", "created_at").map_err(Error::Db)?,
        ip: row.try_get("", "client_ip").map_err(Error::Db)?,
        user_agent: row.try_get("", "user_agent").map_err(Error::Db)?,
    })
}

/// WebSocket 连接票据的有效期（秒）。
///
/// 短是故意的：票据会出现在 `?ticket=` 里，可能被访问日志记下来。它只是「这条会话刚被
/// 证明过」的一次性凭据，够客户端连上就行——断线重连时前端会重新要一张。
pub const WS_TICKET_TTL_SECS: i64 = 60;

/// 票据签名用的进程级密钥。
///
/// 只在本进程内有效：控制面重启后旧票据全部作废，客户端重新要一张就行（`/auth/session`
/// 与 `/auth/ws-ticket` 都会给新的）。控制面是单写者部署，没有跨实例共享票据的需求。
static WS_TICKET_KEY: std::sync::LazyLock<[u8; 32]> = std::sync::LazyLock::new(|| {
    let mut key = [0_u8; 32];
    getrandom::fill(&mut key).expect("系统随机源不可用，无法生成 WebSocket 票据密钥");
    key
});

/// 给会话签一张 WebSocket 连接票据。
///
/// 形状：`<过期毫秒>.<签名>`，签名 = `sha256(密钥 ‖ 会话 id ‖ 过期毫秒)` 的前 128 位。
/// 不用 HMAC 也不用额外依赖：这里只需要「别人猜不出、我们算得回」，而验证时永远是
/// 我们自己拼的消息，长度扩展攻击无从下手。
///
/// 票据**不落库**：它就是会话 id 的一个限时签名，吊销会话后立即失效（握手时会重新查库）。
pub fn issue_ws_ticket(session_id: &str) -> String {
    let expires_ms = now_ms() + WS_TICKET_TTL_SECS * 1_000;
    let signature = ws_signature(session_id, expires_ms);
    // 会话 id 一起带上：验票时不必再查「签名 → 会话」的映射表；签名覆盖前两段，
    // 改了会话 id 就验不过
    format!("{expires_ms}.{session_id}.{signature}")
}

/// 校验票据，返回它指向的会话 id。
///
/// 只做「这张票是我们签的、还没过期」；会话是否仍然有效由 [`authenticate_session`]
/// 再查一次库——两关都过才放行，所以吊销会话能立刻掐断票据。
pub fn verify_ws_ticket(ticket: &str) -> Option<String> {
    let mut parts = ticket.split('.');
    let expires = parts.next()?;
    let session_id = parts.next()?;
    let signature = parts.next()?;
    if parts.next().is_some() || session_id.is_empty() || signature.is_empty() {
        return None;
    }
    let expires_ms: i64 = expires.parse().ok()?;
    if expires_ms < now_ms() {
        return None;
    }
    let expected = ws_signature(session_id, expires_ms);
    constant_time_eq(signature.as_bytes(), expected.as_bytes()).then(|| session_id.to_string())
}

/// 登录票据的有效期（秒）。
///
/// 它是「口令已经验过」的限时证明：绑定页与验证码页都拿它当代替会话的凭据，
/// 所以不能给长——过了这一段就得重新输口令。
pub const LOGIN_TICKET_TTL_SECS: i64 = 600;

/// 登录票据的用途。绑定与验证**互不通用**：拿验证票据去重设种子，等于把
/// 「已绑定的人」降级成「正在绑定的人」，那是另一个账号状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketPurpose {
    /// 还没绑定，去完成绑定
    Bind,
    /// 已绑定，去校验验证码
    Verify,
}

impl TicketPurpose {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bind => "bind",
            Self::Verify => "verify",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "bind" => Some(Self::Bind),
            "verify" => Some(Self::Verify),
            _ => None,
        }
    }
}

/// 签发登录票据：`<过期毫秒>.<用途>.<账号 id>.<签名>`。
///
/// 不落库：它就是「这个人的口令刚被验过」的一次性证明，控制面重启后全部作废是
/// 可以接受的（用户重新输一次口令即可）。签名覆盖前三段，改任何一段都验不过。
pub fn issue_login_ticket(user_id: &str, purpose: TicketPurpose) -> String {
    let expires_ms = now_ms() + LOGIN_TICKET_TTL_SECS * 1_000;
    let signature = login_signature(user_id, purpose, expires_ms);
    format!("{expires_ms}.{}.{user_id}.{signature}", purpose.as_str())
}

/// 校验登录票据，通过时返回账号 id。用途不符、过期、伪造都是 `None`。
pub fn verify_login_ticket(ticket: &str, purpose: TicketPurpose) -> Option<String> {
    let mut parts = ticket.split('.');
    let expires = parts.next()?;
    let raw_purpose = parts.next()?;
    let user_id = parts.next()?;
    let signature = parts.next()?;
    if parts.next().is_some() || user_id.is_empty() || signature.is_empty() {
        return None;
    }
    if TicketPurpose::parse(raw_purpose)? != purpose {
        return None;
    }
    let expires_ms: i64 = expires.parse().ok()?;
    if expires_ms < now_ms() {
        return None;
    }
    let expected = login_signature(user_id, purpose, expires_ms);
    constant_time_eq(signature.as_bytes(), expected.as_bytes()).then(|| user_id.to_string())
}

fn login_signature(user_id: &str, purpose: TicketPurpose, expires_ms: i64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(*WS_TICKET_KEY);
    hasher.update(b"login");
    hasher.update(user_id.as_bytes());
    hasher.update(purpose.as_str().as_bytes());
    hasher.update(expires_ms.to_be_bytes());
    let digest = hasher.finalize();
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 账号是否可用（存在且未禁用）。
///
/// 登录第二阶段只有账号 id（票据里带的），没有口令可再验一遍；禁用与删除都得
/// 在这里补查一次，否则「十秒前被禁用」的账号还能走完登录。
pub async fn is_active(db: &DatabaseConnection, user_id: &str) -> Result<bool, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT 1 FROM "xdsd"."users" WHERE "id" = $1::uuid AND "disabled" = false"#,
        [user_id.into()],
    );
    Ok(db.query_one_raw(stmt).await?.is_some())
}

fn ws_signature(session_id: &str, expires_ms: i64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(*WS_TICKET_KEY);
    hasher.update(session_id.as_bytes());
    hasher.update(expires_ms.to_be_bytes());
    let digest = hasher.finalize();
    // 128 位足够：伪造一张票要在 40 秒窗口里猜对 2^128 次
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

/// 签发令牌。`ttl` 超过 `kind` 对应的上限时按上限截断。
/// 会话来源。
///
/// **只用于审计与排查，不参与鉴权**。光看 `kind` 分不出「浏览器登录」和「CI 用口令
/// 换令牌」——两者签的都是 `kind = 'session'`，有效期规则也一样；这一列补上这个区分，
/// 用来回答「这些令牌是谁换的」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientSource {
    /// 浏览器登录（`/auth/login`、`/auth/login/totp`）。
    Browser,
    /// 命令行（CLI 通道）。
    Cli,
    /// CI / 脚本（`/auth/token` 用账号口令换的令牌）。
    Ci,
}

impl ClientSource {
    /// 落库用的字面量，与 `sessions_client_chk` 的取值一致。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Browser => "browser",
            Self::Cli => "cli",
            Self::Ci => "ci",
        }
    }
}

/// 签发一个浏览器会话令牌。
///
/// 等价于 [`issue_token_as`] 且来源为 [`ClientSource::Browser`]；CLI 与 CI 路径
/// 用 `issue_token_as` 显式标出来源。
pub async fn issue_token(
    db: &DatabaseConnection,
    user_id: &str,
    kind: &str,
    ttl: std::time::Duration,
    client_ip: Option<std::net::IpAddr>,
    user_agent: Option<&str>,
) -> Result<(Token, String), Error> {
    issue_token_as(
        db,
        user_id,
        kind,
        ClientSource::Browser,
        ttl,
        client_ip,
        user_agent,
    )
    .await
}

/// 签发令牌并记下来源。
pub async fn issue_token_as(
    db: &DatabaseConnection,
    user_id: &str,
    kind: &str,
    client: ClientSource,
    ttl: std::time::Duration,
    client_ip: Option<std::net::IpAddr>,
    user_agent: Option<&str>,
) -> Result<(Token, String), Error> {
    let cap = match kind {
        "ci" => std::time::Duration::from_secs(CI_TOKEN_MAX_DAYS * 86_400),
        // 会话上限即允许申请的最长天数：普通登录只给默认时长，传超了按上限截断
        "session" => std::time::Duration::from_secs(KEEP_SIGNED_DAYS * 86_400),
        // 未知 kind 不给长会话：将来新增的 kind 不该因为没列出来就默认拿到长有效期
        _ => std::time::Duration::from_secs(SESSION_TTL_HOURS * 3_600),
    };
    let ttl = ttl.min(cap);

    let token = new_token();
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."sessions"
               ("user_id", "kind", "client", "token_hash", "expires_at", "client_ip", "user_agent")
           VALUES ($1::uuid, $2, $3, $4, now() + ($5::bigint * interval '1 millisecond'),
                   $6::inet, $7)
           RETURNING to_char("expires_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "expires_at""#,
        [
            user_id.into(),
            kind.into(),
            client.as_str().into(),
            token_hash(&token).into(),
            (ttl.as_millis() as i64).into(),
            client_ip.map(|ip| ip.to_string()).into(),
            user_agent.into(),
        ],
    );
    let row = db
        .query_one_raw(stmt)
        .await?
        .ok_or_else(|| Error::Db(DbErr::RecordNotInserted))?;
    Ok((token, row.try_get("", "expires_at").map_err(Error::Db)?))
}

/// 校验令牌：未过期、未吊销、账号未禁用才算通过。
///
/// `cli` 通道是唯一没有账号的载体：它跳过「账号是否禁用」这一条（没有账号可禁），
/// 失效只靠吊销。
///
/// 命中后更新 `last_used_at`——失败不影响认证结果（时间戳只是观测）。
pub async fn authenticate(
    db: &DatabaseConnection,
    token: &Token,
) -> Result<Option<Authenticated>, Error> {
    load_session(
        db,
        r#"s."token_hash" = $1"#,
        sea_orm::Value::from(token_hash(token)),
    )
    .await
}

/// 按会话 id 认证——给「已经用别的方式证明过身份」的通道用（当前只有 WebSocket 票据）。
///
/// 判定条件与 [`authenticate`] 完全一致（未吊销、未过期、账号未禁用），所以票据泄露的
/// 窗口收在票据自身那几十秒里：吊销会话立刻失效。
pub async fn authenticate_session(
    db: &DatabaseConnection,
    session_id: &str,
) -> Result<Option<Authenticated>, Error> {
    load_session(
        db,
        r#"s."id" = $1::uuid"#,
        sea_orm::Value::from(session_id.to_string()),
    )
    .await
}

/// 认证查询的唯一实现：`filter` 是 WHERE 里定位那一条会话的条件。
async fn load_session(
    db: &DatabaseConnection,
    filter: &str,
    value: sea_orm::Value,
) -> Result<Option<Authenticated>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT u."id"::text AS "user_id", u."email", u."nickname",
                  s."id"::text AS "session_id", s."kind",
                  to_char(s."expires_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "expires_at",
                  coalesce(array_to_string(s."allowed_cidrs", ','), '') AS "allowed_cidrs"
             FROM "xdsd"."sessions" s
             LEFT JOIN "xdsd"."users" u ON u."id" = s."user_id"
            WHERE {filter}
              AND s."revoked_at" IS NULL
              AND s."expires_at" > now()
              AND (s."kind" = 'cli' OR u."disabled" = false)"#
        ),
        [value],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(None);
    };

    // 按会话 id 更新：两条入口（令牌 / 会话 id）共用这一段，不必再传令牌
    let session_id: String = row.try_get("", "session_id").map_err(Error::Db)?;
    // 观测字段，写失败不影响认证结论；内部按分钟节流，见 `touch_session`
    if let Err(err) = touch_session(db, &session_id).await {
        tracing::debug!(error = %err, "更新 last_used_at 失败");
    }

    // cli 行的 email/nickname 是 NULL，只在有账号时才取
    let user_id: Option<String> = row.try_get("", "user_id").map_err(Error::Db)?;
    let user = match user_id {
        Some(id) => Some(User {
            id,
            email: row.try_get("", "email").map_err(Error::Db)?,
            nickname: row.try_get("", "nickname").map_err(Error::Db)?,
        }),
        None => None,
    };
    let cidrs: String = row.try_get("", "allowed_cidrs").map_err(Error::Db)?;

    Ok(Some(Authenticated {
        user,
        session_id,
        kind: row.try_get("", "kind").map_err(Error::Db)?,
        expires_at: row.try_get("", "expires_at").map_err(Error::Db)?,
        allowed_cidrs: split_cidrs(&cidrs),
    }))
}

// ---------------------------------------------------------------------------
// CLI 通道授权
// ---------------------------------------------------------------------------

/// CLI 通道授权的 `kind` 取值。
pub const CLI_TOKEN_KIND: &str = "cli";

/// CLI 通道授权的默认有效期：100 年。
///
/// 失效手段是**吊销**。
pub const CLI_TOKEN_TTL_DAYS: i64 = 36_500;

/// 当前有效的 CLI 通道授权。**不含明文**——库里只有 sha256，明文只在签发那一刻存在。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliGrant {
    pub id: String,
    /// `true` = ctl 托管（启动时轮换）；`false` = 人工创建给某台机器用
    pub auto_created: bool,
    /// 允许的来源网段；空 = 不限
    pub allowed_cidrs: Vec<String>,
    /// UTC，RFC3339
    pub created_at: String,
    /// UTC，RFC3339；从未用过为 `None`
    pub last_used_at: Option<String>,
}

/// 列出全部有效的 CLI 授权（自动的排前面，其余按创建时间倒序）。
///
/// 条数不设上限：每台远程机器一条，各自吊销互不影响。ctl 托管的那条由
/// partial unique index 保证只有一条。
pub async fn list_cli_grants(db: &DatabaseConnection) -> Result<Vec<CliGrant>, Error> {
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "auto_created",
                  coalesce(array_to_string("allowed_cidrs", ','), '') AS "allowed_cidrs",
                  to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at",
                  to_char("last_used_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "last_used_at"
             FROM "xdsd"."sessions"
            WHERE "kind" = 'cli' AND "revoked_at" IS NULL
            ORDER BY "auto_created" DESC, "created_at" DESC"#,
    );
    let rows = db.query_all_raw(stmt).await?;
    rows.iter()
        .map(|row| {
            let cidrs: String = row.try_get("", "allowed_cidrs")?;
            Ok(CliGrant {
                id: row.try_get("", "id")?,
                auto_created: row.try_get("", "auto_created")?,
                allowed_cidrs: split_cidrs(&cidrs),
                created_at: row.try_get("", "created_at")?,
                last_used_at: row.try_get("", "last_used_at")?,
            })
        })
        .collect::<Result<Vec<_>, DbErr>>()
        .map_err(Error::Db)
}

/// 轮换 **ctl 托管**的授权：吊销旧的自动行、签一枚新的，明文返回。
///
/// ctl 每次启动都调它——这样「库里有授权但本机文件丢了」不会再让 CLI 永久失联，
/// 也保证本机文件里的令牌永远是最新的那枚。人工创建的授权不受影响。
pub async fn rotate_auto_cli_grant(
    db: &DatabaseConnection,
    allowed_cidrs: &[String],
) -> Result<Token, Error> {
    let cidrs = normalize_cidrs(allowed_cidrs)?;
    let token = new_token();

    // 只吊销自动创建的那条：人工创建的是别人机器的，不碰
    let revoke = Statement::from_string(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."sessions" SET "revoked_at" = now()
            WHERE "kind" = 'cli' AND "auto_created" AND "revoked_at" IS NULL"#,
    );
    let insert = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."sessions"
                ("user_id", "kind", "client", "auto_created", "token_hash", "expires_at", "allowed_cidrs")
           VALUES (NULL, 'cli', 'cli', true, $1, now() + ($2::bigint * interval '1 day'), $3::text::cidr[])"#,
        [
            token_hash(&token).into(),
            CLI_TOKEN_TTL_DAYS.into(),
            cidr_literal(&cidrs).into(),
        ],
    );

    // 同一事务：吊销成功但插入失败会让 CLI 直接失联，必须一起成败
    let txn = db.begin().await?;
    txn.execute_raw(revoke).await?;
    txn.execute_raw(insert).await?;
    txn.commit().await?;
    clear_cli_ack(db).await;
    Ok(token)
}

/// 人工创建一条 CLI 授权，给某台远程机器用。
pub async fn create_cli_grant(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    allowed_cidrs: &[String],
) -> Result<(String, Token), Error> {
    let cidrs = normalize_cidrs(allowed_cidrs)?;
    let token = new_token();
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."sessions"
                ("user_id", "kind", "client", "auto_created", "token_hash", "expires_at", "allowed_cidrs")
           VALUES (NULL, 'cli', 'cli', false, $1, now() + ($2::bigint * interval '1 day'), $3::text::cidr[])
           RETURNING "id"::text AS "id""#,
        [
            token_hash(&token).into(),
            CLI_TOKEN_TTL_DAYS.into(),
            cidr_literal(&cidrs).into(),
        ],
    );
    let txn = db.begin().await?;
    let row = txn.query_one_raw(stmt).await?;
    let id: String = match row {
        Some(row) => row.try_get("", "id").map_err(Error::Db)?,
        None => return Err(Error::Db(DbErr::RecordNotInserted)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: None,
            action: audit::action::CLI_GRANT_CREATE,
            resource_type: audit::resource::CLI_GRANT,
            resource_key: id.clone(),
            old_value: None,
            new_value: Some(serde_json::json!({ "allowed_cidrs": cidrs }).to_string()),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    clear_cli_ack(db).await;
    Ok((id, token))
}

/// 这枚令牌是不是「ctl 托管的那条，且仍然有效」。
///
/// 只用于启动时核对本机 `registry.json` 里的凭据——**不更新 `last_used_at`**，
/// 启动时的核对不算一次使用。
pub async fn is_valid_auto_cli_token(
    db: &DatabaseConnection,
    token: &Token,
) -> Result<bool, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT EXISTS (
               SELECT 1 FROM "xdsd"."sessions"
                WHERE "token_hash" = $1
                  AND "kind" = 'cli'
                  AND "auto_created"
                  AND "revoked_at" IS NULL
                  AND "expires_at" > now()
           ) AS "ok""#,
        [token_hash(token).into()],
    );
    let row = db
        .query_one_raw(stmt)
        .await?
        .ok_or_else(|| Error::Db(DbErr::RecordNotFound("EXISTS 应总有结果".into())))?;
    row.try_get::<bool>("", "ok").map_err(Error::Db)
}

/// 按 id 吊销一条 CLI 授权（人工创建的用这个）。返回是否真的吊销了。
pub async fn revoke_cli_grant(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
) -> Result<bool, Error> {
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."sessions" SET "revoked_at" = now()
            WHERE "id" = $1::uuid AND "kind" = 'cli' AND "revoked_at" IS NULL"#,
        [id.into()],
    );
    let result = txn.execute_raw(stmt).await?;
    let revoked = result.rows_affected() > 0;
    if revoked {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: None,
                action: audit::action::CLI_GRANT_REVOKE,
                resource_type: audit::resource::CLI_GRANT,
                resource_key: id.to_string(),
                old_value: None,
                new_value: Some(r#"{"revoked": true}"#.to_string()),
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(revoked)
}

/// 凭据换了就该重新提示：清掉 `settings` 里的「已确认」标记。
///
/// 失败只记日志——签发已经成功，不该因为一个提示标记回滚掉。
async fn clear_cli_ack(db: &DatabaseConnection) {
    if let Err(err) = crate::settings::clear_cli_ack(db).await {
        tracing::debug!(error = %err, "清除 CLI 授权提示标记失败");
    }
}

/// `array_to_string` 出来的逗号串还原成列表。
fn split_cidrs(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 校验并归一化网段列表。空列表 = 不限来源。
///
/// 只接受 `a.b.c.d/nn`、`::1/nn` 或裸 IP（裸 IP 按单主机处理）。
pub fn normalize_cidrs(raw: &[String]) -> Result<Vec<String>, Invalid> {
    raw.iter()
        .map(|item| {
            let item = item.trim();
            let (addr, len) = match item.split_once('/') {
                Some((addr, len)) => {
                    let len: u8 = len.trim().parse().map_err(|_| Invalid::Cidr)?;
                    (addr, Some(len))
                }
                None => (item, None),
            };
            let ip: std::net::IpAddr = addr.trim().parse().map_err(|_| Invalid::Cidr)?;
            let max = if ip.is_ipv4() { 32 } else { 128 };
            let len = len.unwrap_or(max);
            if len > max {
                return Err(Invalid::Cidr);
            }
            // 统一写成网络号：`10.0.0.5/8` 与 `10.0.0.0/8` 是同一个网段
            Ok(format!("{}/{}", network_of(ip, len), len))
        })
        .collect()
}

/// 来源 IP 是否落在任一网段内。空列表 = 不限。
///
/// 只对**直连**有意义：ctl 前面的反代会把对端地址变成反代自己（见 `AGENTS.md`）。
pub fn ip_allowed(ip: std::net::IpAddr, cidrs: &[String]) -> bool {
    if cidrs.is_empty() {
        return true;
    }
    cidrs.iter().any(|item| {
        let Ok(normalized) = normalize_cidrs(std::slice::from_ref(item)) else {
            return false;
        };
        let Some((addr, len)) = normalized[0].split_once('/') else {
            return false;
        };
        let Ok(net) = addr.parse::<std::net::IpAddr>() else {
            return false;
        };
        let Ok(len) = len.parse::<u8>() else {
            return false;
        };
        same_network(ip, net, len)
    })
}

fn network_of(ip: std::net::IpAddr, len: u8) -> std::net::IpAddr {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    match ip {
        IpAddr::V4(addr) => {
            let mask = if len == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(len))
            };
            IpAddr::V4(Ipv4Addr::from(u32::from(addr) & mask))
        }
        IpAddr::V6(addr) => {
            let mask = if len == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(len))
            };
            IpAddr::V6(Ipv6Addr::from(u128::from(addr) & mask))
        }
    }
}

fn same_network(ip: std::net::IpAddr, net: std::net::IpAddr, len: u8) -> bool {
    // 地址族不同永远不匹配（`::1` 不代表 `127.0.0.1`）
    let same_family = matches!(
        (ip, net),
        (std::net::IpAddr::V4(_), std::net::IpAddr::V4(_))
            | (std::net::IpAddr::V6(_), std::net::IpAddr::V6(_))
    );
    same_family && network_of(ip, len) == net
}

/// PG 的 `cidr[]` 字面量：`{a,b}` / `{}`。
fn cidr_literal(cidrs: &[String]) -> String {
    if cidrs.is_empty() {
        "{}".to_string()
    } else {
        format!("{{{}}}", cidrs.join(","))
    }
}

/// 列出全部账号，按邮箱升序（citext 的排序即大小写不敏感）。
pub async fn list_users(db: &DatabaseConnection) -> Result<Vec<UserRecord>, Error> {
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "email", "nickname", "disabled",
                  ("locked_until" IS NOT NULL AND "locked_until" > now()) AS "locked",
                  to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at"
             FROM "xdsd"."users"
            ORDER BY "email""#,
    );
    let rows = db.query_all_raw(stmt).await?;
    rows.iter()
        .map(|row| {
            Ok(UserRecord {
                id: row.try_get("", "id")?,
                email: row.try_get("", "email")?,
                nickname: row.try_get("", "nickname")?,
                disabled: row.try_get("", "disabled")?,
                locked: row.try_get("", "locked")?,
                created_at: row.try_get("", "created_at")?,
            })
        })
        .collect::<Result<Vec<_>, DbErr>>()
        .map_err(Error::Db)
}

/// 按「id 或邮箱」定位账号——命令行里两种写法都常见。
///
/// 先按 UUID 试（id 是规范引用），不是 UUID 或查不到再按邮箱（citext，大小写不敏感）。
pub async fn find(db: &DatabaseConnection, key: &str) -> Result<Option<User>, Error> {
    let key = key.trim();
    if key.is_empty() {
        return Ok(None);
    }
    if uuid::Uuid::try_parse(key).is_ok()
        && let Some(user) = find_by_id(db, key).await?
    {
        return Ok(Some(user));
    }
    find_by_email(db, key).await
}

async fn find_by_id(db: &DatabaseConnection, id: &str) -> Result<Option<User>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "email", "nickname" FROM "xdsd"."users" WHERE "id" = $1::uuid"#,
        [id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(None);
    };
    Ok(Some(User {
        id: row.try_get("", "id").map_err(Error::Db)?,
        email: row.try_get("", "email").map_err(Error::Db)?,
        nickname: row.try_get("", "nickname").map_err(Error::Db)?,
    }))
}

async fn find_by_email(db: &DatabaseConnection, email: &str) -> Result<Option<User>, Error> {
    let Some(email) = normalize_email(email) else {
        return Ok(None);
    };
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "email", "nickname" FROM "xdsd"."users" WHERE "email" = $1::citext"#,
        [email.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(None);
    };
    Ok(Some(User {
        id: row.try_get("", "id").map_err(Error::Db)?,
        email: row.try_get("", "email").map_err(Error::Db)?,
        nickname: row.try_get("", "nickname").map_err(Error::Db)?,
    }))
}

/// 改口令。已吊销的会话不受影响——它们已经过期或被登出，
/// 但**在改口令后应当失效**，否则旧口令泄露的场景等于没修。
pub async fn set_password(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    user_id: &str,
    password: &str,
) -> Result<(), Error> {
    if !validate_password(password) {
        return Err(Error::Invalid(Invalid::Password));
    }
    let hash = hash_password(password)?;
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."users" SET "password_hash" = $2 WHERE "id" = $1::uuid"#,
        [user_id.into(), hash.into()],
    );
    let affected = txn.execute_raw(stmt).await?.rows_affected();
    if affected == 0 {
        return Err(Error::Db(DbErr::RecordNotFound(format!(
            "账号 {user_id} 不存在"
        ))));
    }
    // 改口令同时吊销全部会话：旧口令泄露的场景下，光改口令不够
    let revoke = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."sessions" SET "revoked_at" = now()
            WHERE "user_id" = $1::uuid AND "revoked_at" IS NULL"#,
        [user_id.into()],
    );
    txn.execute_raw(revoke).await?;
    // 口令本身不进审计，只记动作
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: None,
            action: audit::action::USER_SET_PASSWORD,
            resource_type: audit::resource::USER,
            resource_key: user_id.to_string(),
            old_value: None,
            new_value: None,
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(())
}

/// 改自己的展示名（昵称）。`None` / 空串 = 不设昵称。
pub async fn update_profile(
    db: &DatabaseConnection,
    user_id: &str,
    nickname: Option<&str>,
) -> Result<User, Error> {
    let nickname = match nickname {
        None => None,
        Some(raw) => normalize_nickname(raw)?,
    };
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."users"
              SET "nickname" = $2::citext, "updated_at" = now()
            WHERE "id" = $1::uuid
        RETURNING "id"::text AS "id", "email", "nickname""#,
        [user_id.into(), nickname.clone().into()],
    );
    let row = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => row,
        // 唯一键撞车：两个人挑到同一个昵称。昵称是展示名，不让它变成身份冲突
        Ok(None) => return Err(Error::NotFound),
        Err(err) if violates(&err, "users_nickname_key") => return Err(Error::DuplicateNickname),
        Err(err) => return Err(Error::Db(err)),
    };
    let user = User {
        id: row.try_get("", "id").map_err(Error::Db)?,
        email: row.try_get("", "email").map_err(Error::Db)?,
        nickname: row.try_get("", "nickname").map_err(Error::Db)?,
    };
    // 本人改自己的展示名：不进审计（审计只记管理员对账号的动作）
    txn.commit().await?;
    Ok(user)
}

/// 自助改口令：要先证明自己是本人（当前口令），**当前这条会话保留**，其余全部吊销。
///
/// 管理员那条 [`set_password`] 是另一回事（不验旧口令、全吊销），两者的差别就是
/// 「有没有旧口令」——自助路径上不能省这一步，否则一个被盗的会话就能把口令换掉。
pub async fn change_own_password(
    db: &DatabaseConnection,
    user_id: &str,
    keep_session_id: &str,
    current: &str,
    new: &str,
) -> Result<(), Error> {
    if !validate_password(new) {
        return Err(Error::Invalid(Invalid::Password));
    }
    // 先取哈希再在内存里验：`verify_password` 是纯计算，不该占着事务
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "password_hash" FROM "xdsd"."users" WHERE "id" = $1::uuid"#,
        [user_id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await.map_err(Error::Db)? else {
        return Err(Error::NotFound);
    };
    let phc: String = row.try_get("", "password_hash").map_err(Error::Db)?;
    if !verify_password(current, &phc) {
        return Err(Error::WrongPassword);
    }
    // 改了等于没改：多半是只填了确认框，明确拒掉比静默通过好
    if current == new {
        return Err(Error::Invalid(Invalid::PasswordUnchanged));
    }
    let hash = hash_password(new)?;

    let txn = db.begin().await?;
    let update = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."users" SET "password_hash" = $2, "updated_at" = now()
            WHERE "id" = $1::uuid"#,
        [user_id.into(), hash.into()],
    );
    txn.execute_raw(update).await?;
    // 除当前这条之外全部失效：别的设备用旧口令登进来的会话不该继续活着
    let revoke = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."sessions" SET "revoked_at" = now()
            WHERE "user_id" = $1::uuid AND "revoked_at" IS NULL AND "id" <> $2::uuid"#,
        [user_id.into(), keep_session_id.into()],
    );
    txn.execute_raw(revoke).await?;
    // 本人改自己的口令：不进审计（管理员改别人的口令才记）
    txn.commit().await?;
    Ok(())
}

/// 账号的偏好（`users.settings`）
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Prefs {
    pub language: Option<String>,
    /// 是否同意用邮箱接收系统通知。`None` = 还没表过态
    #[serde(default)]
    pub notify_email: Option<bool>,
}

/// 允许的语言。与前端 `Language` 类型一一对应；新增语言要两边一起加。
pub const LANGUAGES: [&str; 2] = ["zh-CN", "en-US"];

/// 能写进 `users.settings` 的键。清单外的一律拒绝：这一列被界面直读，
/// 放进去的脏键会一直跟着这个账号。
pub const SETTING_KEYS: [&str; 2] = ["language", "notifyEmail"];

/// 读账号偏好。账号不存在返回 `Error::NotFound`。
pub async fn prefs(db: &DatabaseConnection, user_id: &str) -> Result<Prefs, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT COALESCE("settings", '{}'::jsonb)::text AS "settings"
             FROM "xdsd"."users" WHERE "id" = $1::uuid"#,
        [user_id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await.map_err(Error::Db)? else {
        return Err(Error::NotFound);
    };
    let raw: String = row.try_get("", "settings").map_err(Error::Db)?;

    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

/// 允许的偏好项与取值白名单。键不认识直接拒，别让脏键进库。
fn validate_setting(key: &str, value: &SettingValue) -> Result<(), Error> {
    match (key, value) {
        ("language", SettingValue::Text(language)) => {
            if LANGUAGES.contains(&language.as_str()) {
                Ok(())
            } else {
                Err(Error::Invalid(Invalid::Language))
            }
        }
        // 布尔项：同意与否都是合法值，缺的是「表态」这件事本身
        ("notifyEmail", SettingValue::Bool(_)) => Ok(()),
        // 键认识但类型不对：与「不认识的键」分开报，否则前端会去查键名拼写
        ("language" | "notifyEmail", _) => Err(Error::Invalid(Invalid::SettingType)),
        _ => Err(Error::Invalid(Invalid::UnknownSetting)),
    }
}

/// 设置**单个**偏好项。只合并这一键，其余 settings 原样保留。
///
/// 偏好是人自己的，所以调用方是「本人」而不是管理员——权限判定在路由层
/// （`/auth/settings/{key}` 只要求登录）。
pub async fn set_setting(
    db: &DatabaseConnection,
    user_id: &str,
    key: &str,
    value: &SettingValue,
) -> Result<SettingValue, Error> {
    validate_setting(key, value)?;
    let json = serde_json::to_string(value)
        .map_err(|err| Error::Db(DbErr::Json(format!("偏好项 {key} 无法序列化：{err}"))))?;
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        // `$3::jsonb` 收的是 JSON 文本：`true` 落成布尔、`"zh-CN"` 落成字符串，
        // 读回去不用再猜类型
        r#"UPDATE "xdsd"."users"
              SET "settings" = COALESCE("settings", '{}'::jsonb)
                               || jsonb_build_object($2::text, $3::jsonb),
                  "updated_at" = now()
            WHERE "id" = $1::uuid
        RETURNING "id"::text AS "id""#,
        [user_id.into(), key.into(), json.into()],
    );
    let affected = txn.query_one_raw(stmt).await.map_err(Error::Db)?.is_some();
    if !affected {
        return Err(Error::NotFound);
    }

    // 偏好是本人对自己的设置：不用审计

    txn.commit().await?;
    Ok(value.clone())
}

/// 清掉单个偏好项（回到默认：语言跟浏览器、布尔项回到「没表过态」）。
pub async fn clear_setting(db: &DatabaseConnection, user_id: &str, key: &str) -> Result<(), Error> {
    if !SETTING_KEYS.contains(&key) {
        return Err(Error::Invalid(Invalid::UnknownSetting));
    }
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."users"
              SET "settings" = COALESCE("settings", '{}'::jsonb) - $2::text,
                  "updated_at" = now()
            WHERE "id" = $1::uuid"#,
        [user_id.into(), key.into()],
    );
    let affected = txn
        .execute_raw(stmt)
        .await
        .map_err(Error::Db)?
        .rows_affected();
    if affected == 0 {
        return Err(Error::NotFound);
    }
    txn.commit().await?;
    Ok(())
}

/// 启用 / 禁用账号。返回是否真的改了（幂等）。/// 启用 / 禁用账号。返回是否真的改了（幂等）。
pub async fn set_disabled(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    user_id: &str,
    disabled: bool,
) -> Result<bool, Error> {
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."users" SET "disabled" = $2
            WHERE "id" = $1::uuid AND "disabled" <> $2"#,
        [user_id.into(), disabled.into()],
    );
    let affected = txn.execute_raw(stmt).await?.rows_affected();
    if affected > 0 && disabled {
        // 禁用即踢下线：否则已签发的会话还能用到它自己到期
        let revoke = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"UPDATE "xdsd"."sessions" SET "revoked_at" = now()
                WHERE "user_id" = $1::uuid AND "revoked_at" IS NULL"#,
            [user_id.into()],
        );
        txn.execute_raw(revoke).await?;
    }
    if affected > 0 {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: None,
                action: audit::action::USER_SET_DISABLED,
                resource_type: audit::resource::USER,
                resource_key: user_id.to_string(),
                old_value: Some(format!(r#"{{"disabled": {}}}"#, !disabled)),
                new_value: Some(format!(r#"{{"disabled": {disabled}}}"#)),
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(affected > 0)
}

/// 按 id 删除账号（会话随外键级联删除）。返回是否真的删了。
pub async fn delete_user_by_id(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    user_id: &str,
) -> Result<bool, Error> {
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."users" WHERE "id" = $1::uuid"#,
        [user_id.into()],
    );
    let result = txn.execute_raw(stmt).await?;
    let deleted = result.rows_affected() > 0;
    if deleted {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: None,
                action: audit::action::USER_DELETE,
                resource_type: audit::resource::USER,
                resource_key: user_id.to_string(),
                old_value: None,
                new_value: None,
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(deleted)
}

/// 删除账号（会话随外键级联删除）。返回是否真的删了。
pub async fn delete_user(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    email: &str,
) -> Result<bool, Error> {
    let Some(email) = normalize_email(email) else {
        return Ok(false);
    };
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."users" WHERE "email" = $1::citext RETURNING "id"::text AS "id""#,
        [email.as_str().into()],
    );
    let deleted_id = match txn.query_one_raw(stmt).await? {
        Some(row) => Some(row.try_get::<String>("", "id").map_err(Error::Db)?),
        None => None,
    };
    if let Some(user_id) = &deleted_id {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: None,
                action: audit::action::USER_DELETE,
                resource_type: audit::resource::USER,
                resource_key: user_id.clone(),
                old_value: Some(serde_json::json!({ "email": email }).to_string()),
                new_value: None,
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(deleted_id.is_some())
}

/// 吊销**当前**会话（登出）。
///
/// 要「登出所有设备」用 [`logout_all`]。
///
/// 返回 `false` 表示这条会话早就撤过或不存在——登出是幂等的。
pub async fn logout_session(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    session_id: &str,
    user_id: &str,
) -> Result<bool, Error> {
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."sessions" SET "revoked_at" = now()
            WHERE "id" = $1::uuid AND "user_id" = $2::uuid AND "revoked_at" IS NULL"#,
        [session_id.into(), user_id.into()],
    );
    let count = txn.execute_raw(stmt).await?.rows_affected();
    if count > 0 {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: None,
                action: audit::action::USER_LOGOUT,
                resource_type: audit::resource::USER,
                resource_key: user_id.to_string(),
                old_value: None,
                new_value: Some(serde_json::json!({ "session_id": session_id }).to_string()),
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(count > 0)
}

/// 字符串是不是一个合法的 UUID。
///
/// 给「路径参数直接进 SQL」的接口用：形状不对就当场判 404，别让它变成一条
/// `invalid input syntax for type uuid` 的 500。
pub fn is_uuid(raw: &str) -> bool {
    uuid::Uuid::try_parse(raw).is_ok()
}

/// 刷新会话的「最近活动时间」。
///
/// **节流到一分钟**：这个值只用来展示，每来一个请求、每 25 秒一次心跳都写一遍毫无收益，
/// 只会把 `sessions` 变写热点。条件写在 SQL 里而不是进程内——多副本/重启都不丢窗口，
/// 也不需要为它维护一张内存表。
pub async fn touch_session(db: &DatabaseConnection, session_id: &str) -> Result<(), Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."sessions"
              SET "last_used_at" = now()
            WHERE "id" = $1::uuid
              AND ("last_used_at" IS NULL OR "last_used_at" < now() - interval '1 minute')"#,
        [session_id.into()],
    );
    db.execute_raw(stmt).await?;
    Ok(())
}

/// 一条会话在列表里的样子（不含令牌哈希）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub id: String,
    pub kind: String,
    /// 来源：`browser` / `cli` / `ci`
    pub client: String,
    /// UTC，RFC3339
    pub created_at: String,
    /// UTC，RFC3339；从未用过为 `None`
    pub last_used_at: Option<String>,
    /// UTC，RFC3339
    pub expires_at: String,
    /// 纯地址（不带掩码）
    pub client_ip: Option<String>,
    pub user_agent: Option<String>,
    /// 是不是调用方手上这条
    pub current: bool,
}

/// 列出某个账号**当前有效**的会话与 CI 令牌（新的在前，调用方自己那条排第一）。
///
/// 只算未吊销、未过期的：列表是「现在还开着的门」，历史记录在审计里。
/// `cli` 通道没有 `user_id`，天然不在这个列表里。
pub async fn list_sessions(
    db: &DatabaseConnection,
    user_id: &str,
    current_session_id: &str,
) -> Result<Vec<SessionRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "kind", "client",
                  to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at",
                  to_char("last_used_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "last_used_at",
                  to_char("expires_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "expires_at",
                  host("client_ip") AS "client_ip", "user_agent",
                  ("id" = $2::uuid) AS "current"
             FROM "xdsd"."sessions"
            WHERE "user_id" = $1::uuid
              AND "revoked_at" IS NULL
              AND "expires_at" > now()
              AND "kind" IN ('session', 'ci')
            ORDER BY ("id" = $2::uuid) DESC, "created_at" DESC"#,
        [user_id.into(), current_session_id.into()],
    );
    let rows = db.query_all_raw(stmt).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(SessionRecord {
            id: row.try_get("", "id").map_err(Error::Db)?,
            kind: row.try_get("", "kind").map_err(Error::Db)?,
            client: row.try_get("", "client").map_err(Error::Db)?,
            created_at: row.try_get("", "created_at").map_err(Error::Db)?,
            last_used_at: row.try_get("", "last_used_at").map_err(Error::Db)?,
            expires_at: row.try_get("", "expires_at").map_err(Error::Db)?,
            client_ip: row.try_get("", "client_ip").map_err(Error::Db)?,
            user_agent: row.try_get("", "user_agent").map_err(Error::Db)?,
            current: row.try_get("", "current").map_err(Error::Db)?,
        });
    }
    Ok(out)
}

/// 吊销该用户的全部会话。返回吊销条数。
pub async fn logout_all(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    user_id: &str,
) -> Result<u64, Error> {
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."sessions" SET "revoked_at" = now()
            WHERE "user_id" = $1::uuid AND "revoked_at" IS NULL"#,
        [user_id.into()],
    );
    let result = txn.execute_raw(stmt).await?;
    let count = result.rows_affected();
    if count > 0 {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: None,
                action: audit::action::USER_LOGOUT_ALL,
                resource_type: audit::resource::USER,
                resource_key: user_id.to_string(),
                old_value: None,
                new_value: Some(serde_json::json!({ "revoked_sessions": count }).to_string()),
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(count)
}

/// PostgreSQL 唯一约束冲突（SQLSTATE 23505）。
fn is_unique_violation(err: &DbErr) -> bool {
    let text = err.to_string();
    text.contains("23505") || text.contains("duplicate key value")
}

/// 冲突是否来自指定索引/约束。`create_user` 用它把邮箱冲突与昵称冲突分开。
fn violates(err: &DbErr, constraint: &str) -> bool {
    is_unique_violation(err) && err.to_string().contains(constraint)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn db() -> DatabaseConnection {
        let url = std::env::var("DATABASE_URL").expect("测试需要 DATABASE_URL");
        crate::migrate(&url).await.expect("迁移失败");
        crate::connect(&url).await.expect("连接 PG 失败")
    }

    fn unique_email(tag: &str) -> String {
        format!("{tag}{}@example.test", std::process::id())
    }

    /// 昵称也全局唯一，测试之间必须错开
    fn unique_nickname(tag: &str) -> String {
        format!("{tag}-{}", std::process::id())
    }

    /// 三态结果里只关心「登录成功的那个人」，其余两种在断言里各写各的
    fn user_of(outcome: LoginOutcome) -> Option<User> {
        match outcome {
            LoginOutcome::Ok(user) => Some(user),
            _ => None,
        }
    }

    /// 登录票据：用途不能串、改任何一段都验不过。
    ///
    /// 用途这一条是安全要求而不是洁癖：验证票据能当绑定票据用的话，
    /// 任何一个刚登录的人都能把「已绑定」重置成「正在绑定」，等于换掉别人的第二因子。
    #[test]
    fn login_ticket_binds_purpose_and_payload() {
        let user = "0193f0c4-0000-7000-8000-000000000000";
        let bind = issue_login_ticket(user, TicketPurpose::Bind);
        assert_eq!(
            verify_login_ticket(&bind, TicketPurpose::Bind).as_deref(),
            Some(user)
        );
        assert!(
            verify_login_ticket(&bind, TicketPurpose::Verify).is_none(),
            "绑定票据不能当验证票据用"
        );

        let verify = issue_login_ticket(user, TicketPurpose::Verify);
        assert!(verify_login_ticket(&verify, TicketPurpose::Bind).is_none());

        // 换账号 id：签名覆盖这一段
        let other = bind.replacen(user, "0193f0c4-0000-7000-8000-000000000001", 1);
        assert!(
            verify_login_ticket(&other, TicketPurpose::Bind).is_none(),
            "改账号 id 必须验不过"
        );

        // 改用途字面量
        let relabelled = bind.replacen(".bind.", ".verify.", 1);
        assert!(verify_login_ticket(&relabelled, TicketPurpose::Bind).is_none());

        assert!(verify_login_ticket("garbage", TicketPurpose::Bind).is_none());
        assert!(verify_login_ticket("", TicketPurpose::Bind).is_none());
    }

    async fn cleanup(db: &DatabaseConnection, email: &str) {
        delete_user(
            db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            email,
        )
        .await
        .expect("清理失败");
    }

    #[tokio::test]
    async fn passwords_are_salted_and_verifiable() {
        let db = db().await;
        let email = unique_email("t-auth-pw");
        let nickname = unique_nickname("t-auth-pw");
        let user = create_user(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
            Some(&nickname),
            "correct horse",
        )
        .await
        .expect("建用户失败");
        assert_eq!(user.email, email, "邮箱应原样（小写）保留");
        assert_eq!(user.nickname.as_deref(), Some(nickname.as_str()));

        let ok = login(&db, &email, "correct horse").await.expect("查询失败");
        assert_eq!(
            user_of(ok).as_ref().map(|one| one.id.clone()),
            Some(user.id.clone())
        );

        assert!(matches!(
            login(&db, &email, "wrong password")
                .await
                .expect("查询失败"),
            LoginOutcome::Invalid
        ));
        assert!(matches!(
            login(&db, "nobody@example.test", "whatever")
                .await
                .expect("查询失败"),
            LoginOutcome::Invalid
        ));

        // 口令不合规直接拒
        assert!(matches!(
            create_user(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &email,
                Some(&nickname),
                "short"
            )
            .await,
            Err(Error::Invalid(Invalid::Password))
        ));
        assert!(matches!(
            create_user(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &email,
                Some(&nickname),
                "long enough but dup"
            )
            .await,
            Err(Error::DuplicateEmail)
        ));
        // 同一昵称不能建第二个账号（大小写不同也算同一个）
        let shouted = nickname.to_uppercase();
        assert!(matches!(
            create_user(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &unique_email("t-auth-pw2"),
                Some(&shouted),
                "long enough"
            )
            .await,
            Err(Error::DuplicateNickname)
        ));

        cleanup(&db, &email).await;
    }

    /// 邮箱大小写与首尾空白归一：同一个账号，不会建出两个
    #[tokio::test]
    async fn email_is_normalized() {
        let db = db().await;
        let email = unique_email("t-auth-norm");
        let upper = format!("  {}  ", email.to_uppercase());
        let nickname = unique_nickname("t-auth-norm");

        let user = create_user(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &upper,
            Some(&nickname),
            "correct horse",
        )
        .await
        .expect("建用户失败");
        assert_eq!(user.email, email, "入库必须是去空白的小写形式");

        // 用任意大小写都能登录
        let ok = login(&db, &email.to_uppercase(), "correct horse")
            .await
            .expect("查询失败");
        assert_eq!(user_of(ok).map(|one| one.id), Some(user.id.clone()));

        // 再建一次是重复，而不是第二个账号
        assert!(matches!(
            create_user(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &upper,
                Some(&unique_nickname("t-auth-norm2")),
                "correct horse"
            )
            .await,
            Err(Error::DuplicateEmail)
        ));

        cleanup(&db, &email).await;
    }

    /// `citext` 才是大小写不敏感的唯一来源：绕过代码归一直接改库，也必须照样匹配
    #[tokio::test]
    async fn citext_drives_case_insensitivity() {
        let db = db().await;
        let email = unique_email("t-auth-ci");
        let user = create_user(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
            None,
            "correct horse",
        )
        .await
        .expect("建用户失败");

        // 绕过 `normalize_email`，把库里的值改成大写
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"UPDATE "xdsd"."users" SET "email" = upper("email") WHERE "id" = $1::uuid"#,
            [user.id.clone().into()],
        );
        db.execute_raw(stmt).await.expect("改大小写失败");

        // 小写登录仍要命中（说明比较是 citext 语义，不是 text 语义）
        let ok = user_of(login(&db, &email, "correct horse").await.expect("查询失败"))
            .expect("大小写不同也应登录成功");
        assert_eq!(ok.id, user.id);

        // 同一邮箱的另一种大小写不能再建账号：唯一约束是 citext 的
        assert!(matches!(
            create_user(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &email.to_uppercase(),
                None,
                "correct horse"
            )
            .await,
            Err(Error::DuplicateEmail)
        ));

        cleanup(&db, &email).await;
    }

    /// 令牌只存哈希：库里查不到明文；过期与吊销后都认证不过
    #[tokio::test]
    async fn tokens_are_hashed_and_revocable() {
        let db = db().await;
        let email = unique_email("t-auth-tk");
        let nickname = unique_nickname("t-auth-tk");
        let user = create_user(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
            Some(&nickname),
            "correct horse",
        )
        .await
        .expect("建用户失败");

        let (token, expires_at) = issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(60),
            None,
            None,
        )
        .await
        .expect("签发失败");
        assert_eq!(token.expose().len(), 64);
        assert!(
            !format!("{token:?}").contains(token.expose()),
            "Debug 必须打码"
        );
        assert!(!expires_at.is_empty());

        let authenticated = authenticate(&db, &token)
            .await
            .expect("校验失败")
            .expect("应通过");
        let user = authenticated.user.expect("会话必须带账号");
        assert_eq!(user.email, email);
        assert_eq!(user.nickname.as_deref(), Some(nickname.as_str()));
        assert_eq!(authenticated.kind, "session");
        assert!(authenticated.allowed_cidrs.is_empty(), "会话不限来源网段");

        // 库里只有哈希，没有明文
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT encode("token_hash", 'hex') AS "hash" FROM "xdsd"."sessions" WHERE "user_id" = $1::uuid"#,
            [user.id.clone().into()],
        );
        let row = db
            .query_one_raw(stmt)
            .await
            .expect("查询失败")
            .expect("应有会话");
        let stored: String = row.try_get("", "hash").expect("读哈希失败");
        assert_ne!(stored, token.expose());
        assert_eq!(
            stored,
            format!("{:x}", Sha256::digest(token.expose().as_bytes()))
        );

        // 吊销全部会话后失效
        let revoked = logout_all(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &user.id,
        )
        .await
        .expect("吊销失败");
        assert_eq!(revoked, 1);
        assert!(authenticate(&db, &token).await.expect("校验失败").is_none());

        cleanup(&db, &email).await;
    }

    /// 过期令牌不通过；CI 令牌的 TTL 被截断到 90 天上限
    #[tokio::test]
    async fn expired_and_capped_ttl() {
        let db = db().await;
        let email = unique_email("t-auth-exp");
        let user = create_user(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
            Some(&unique_nickname("t-auth-exp")),
            "correct horse",
        )
        .await
        .expect("建用户失败");

        // 负 TTL：直接过期
        let (expired, _) = issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::ZERO,
            None,
            None,
        )
        .await
        .expect("签发失败");
        assert!(
            authenticate(&db, &expired)
                .await
                .expect("校验失败")
                .is_none(),
            "已过期不应通过"
        );

        // 超长 TTL 被截断：查库里的 expires_at 与 now() 的差 ≤ 90 天 + 容差
        let (_, _) = issue_token(
            &db,
            &user.id,
            "ci",
            std::time::Duration::from_secs(365 * 86_400),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT (EXTRACT(EPOCH FROM ("expires_at" - now())) / 86400)::bigint AS "days"
                 FROM "xdsd"."sessions" WHERE "user_id" = $1::uuid AND "kind" = 'ci'"#,
            [user.id.clone().into()],
        );
        let row = db
            .query_one_raw(stmt)
            .await
            .expect("查询失败")
            .expect("应有令牌");
        // sqlx-postgres 读 bigint 只能是 i64（u64 会报 unsupported）；常量是 u64 不影响这里
        let days: i64 = row.try_get("", "days").expect("读天数失败");
        assert!(
            days as u64 <= CI_TOKEN_MAX_DAYS,
            "CI 令牌不得超过上限：{days} 天"
        );

        cleanup(&db, &email).await;
    }

    /// 「保持登录」按天数生效，且 `session` 类的硬上限就是 `KEEP_SIGNED_DAYS`
    /// （上限写错会让长会话被静默截短，用户第二天就得重登）
    #[tokio::test]
    async fn keep_signed_days_grants_requested_days() {
        // 纯函数：0 = 默认时长，其余按天数
        assert_eq!(session_ttl(0).as_secs(), SESSION_TTL_HOURS * 3_600);
        assert_eq!(session_ttl(7).as_secs(), 7 * 86_400);
        assert_eq!(session_ttl(3).as_secs(), 3 * 86_400);

        let db = db().await;
        let email = unique_email("t-auth-remember");
        let user = create_user(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
            Some(&unique_nickname("t-auth-remember")),
            "correct horse",
        )
        .await
        .expect("建用户失败");

        // 申请多少天就该拿到多少天
        issue_token(&db, &user.id, "session", session_ttl(7), None, None)
            .await
            .expect("签发失败");
        let days = session_days(&db, &user.id).await;
        assert_eq!(
            days as u64, KEEP_SIGNED_DAYS,
            "应拿到申请的天数，实际 {days}"
        );

        // 即使调用方传一年，`session` 也只会被截到上限，不会短回默认时长
        issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(365 * 86_400),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let days = session_days(&db, &user.id).await;
        assert_eq!(
            days as u64, KEEP_SIGNED_DAYS,
            "超长 TTL 应截到上限，实际 {days}"
        );

        cleanup(&db, &email).await;
    }

    /// 最近一条 `session` 类令牌还剩多少天（整数天）
    async fn session_days(db: &DatabaseConnection, user_id: &str) -> i64 {
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT (EXTRACT(EPOCH FROM ("expires_at" - now())) / 86400)::bigint AS "days"
                 FROM "xdsd"."sessions" WHERE "user_id" = $1::uuid AND "kind" = 'session'
             ORDER BY "created_at" DESC LIMIT 1"#,
            [user_id.into()],
        );
        let row = db
            .query_one_raw(stmt)
            .await
            .expect("查询失败")
            .expect("应有令牌");
        row.try_get("", "days").expect("读天数失败")
    }

    #[test]
    fn ws_ticket_round_trips_and_rejects_tampering() {
        let session_id = "01a2114b-7cc0-7ee2-8548-a08762b2c755";
        let ticket = issue_ws_ticket(session_id);
        assert_eq!(
            verify_ws_ticket(&ticket).as_deref(),
            Some(session_id),
            "自己签的票要能验回会话 id"
        );

        // 换掉会话 id 但保留原签名：签名覆盖了它，必须验不过
        let mut parts: Vec<&str> = ticket.split('.').collect();
        let forged = format!(
            "{}.{}.{}",
            parts[0], "00000000-0000-0000-0000-000000000000", parts[2]
        );
        assert_eq!(verify_ws_ticket(&forged), None, "改了会话 id 必须失效");

        // 改过期时间也过不了（签名覆盖了它）
        parts[0] = "99999999999999";
        let extended = format!("{}.{}.{}", parts[0], parts[1], parts[2]);
        assert_eq!(verify_ws_ticket(&extended), None, "改过期时间必须失效");

        // 形状不对的一律拒
        assert_eq!(verify_ws_ticket(""), None);
        assert_eq!(verify_ws_ticket("nonsense"), None);
        assert_eq!(verify_ws_ticket("1.2.3.4"), None);
    }

    #[test]
    fn token_parse_rejects_foreign_input() {
        assert!(Token::parse("").is_none());
        assert!(Token::parse("Bearer abc").is_none());
        assert!(Token::parse(&"z".repeat(64)).is_none(), "非十六进制应拒绝");
        assert!(Token::parse(&"a".repeat(63)).is_none(), "长度不对应拒绝");
        assert!(
            Token::parse(&"A".repeat(64)).is_some(),
            "大写十六进制应接受并归一化"
        );
    }

    #[test]
    fn nickname_validation() {
        assert_eq!(
            normalize_nickname("  张三  "),
            Ok(Some("张三".to_string())),
            "去首尾空白，保留中文与内部写法"
        );
        assert_eq!(
            normalize_nickname("Ops Team"),
            Ok(Some("Ops Team".to_string()))
        );
        // 32 个中文字符是上限，33 个拒绝（按字符数而不是字节数）
        assert!(normalize_nickname(&"汉".repeat(MAX_NICKNAME_CHARS)).is_ok());
        assert_eq!(
            normalize_nickname(&"汉".repeat(MAX_NICKNAME_CHARS + 1)),
            Err(Invalid::Nickname)
        );

        // 留空不算错，只是「不设昵称」
        for empty in ["", "   ", "\t\n"] {
            assert_eq!(normalize_nickname(empty), Ok(None), "空值应归一为 None");
        }
        for bad in ["带\n控制字符", "tab\there"] {
            assert_eq!(normalize_nickname(bad), Err(Invalid::Nickname));
        }
    }

    /// 昵称非必填：都不填的账号可以同时存在（NULL 之间不比较）
    #[tokio::test]
    async fn nickname_is_optional() {
        let db = db().await;
        let email_a = unique_email("t-auth-nn-a");
        let email_b = unique_email("t-auth-nn-b");

        let a = create_user(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email_a,
            None,
            "correct horse",
        )
        .await
        .expect("不设昵称应成功");
        assert_eq!(a.nickname, None);
        // 空串等价于不设
        let b = create_user(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email_b,
            Some("   "),
            "correct horse",
        )
        .await
        .expect("空串应等价于不设昵称");
        assert_eq!(b.nickname, None);

        cleanup(&db, &email_a).await;
        cleanup(&db, &email_b).await;
    }

    #[test]
    fn email_validation() {
        for ok in [
            "a@b.co",
            "ops@example.com",
            "first.last+tag@sub.example.com",
            "  Admin@Example.COM  ",
        ] {
            assert!(normalize_email(ok).is_some(), "应接受：{ok}");
        }
        assert_eq!(
            normalize_email("  Admin@Example.COM ").as_deref(),
            Some("admin@example.com")
        );

        for bad in [
            "",
            "   ",
            "noatsign",
            "@example.com",
            "user@",
            "user@localhost",
            "user@.com",
            "user@example..com",
            "two@at@example.com",
            "has space@example.com",
            "用户@example.com",
        ] {
            assert!(normalize_email(bad).is_none(), "应拒绝：{bad}");
        }
    }

    /// 网段归一化与匹配：`10.0.0.5/8` 与 `10.0.0.0/8` 是同一个网段。
    #[test]
    fn cidr_normalization_and_matching() {
        assert_eq!(
            normalize_cidrs(&["10.0.0.5/8".to_string()]).expect("合法"),
            vec!["10.0.0.0/8".to_string()]
        );
        assert_eq!(
            normalize_cidrs(&[" 127.0.0.1 ".to_string()]).expect("合法"),
            vec!["127.0.0.1/32".to_string()]
        );
        assert_eq!(
            normalize_cidrs(&["::1".to_string()]).expect("合法"),
            vec!["::1/128".to_string()]
        );
        assert!(normalize_cidrs(&[]).expect("空列表合法").is_empty());
        // 越界前缀、非 IP、空串一律拒绝
        for bad in ["10.0.0.0/33", "::1/129", "not-an-ip", "", "10.0.0.0/"] {
            assert!(
                normalize_cidrs(&[bad.to_string()]).is_err(),
                "应拒绝：{bad}"
            );
        }

        let cidrs = normalize_cidrs(&["10.0.0.0/8".to_string(), "192.168.1.0/24".to_string()])
            .expect("合法");
        assert!(ip_allowed("10.1.2.3".parse().expect("IP"), &cidrs));
        assert!(ip_allowed("192.168.1.200".parse().expect("IP"), &cidrs));
        assert!(!ip_allowed("192.168.2.1".parse().expect("IP"), &cidrs));
        // 地址族不同不算匹配
        assert!(!ip_allowed("::1".parse().expect("IP"), &cidrs));
        // 空列表 = 不限来源
        assert!(ip_allowed("8.8.8.8".parse().expect("IP"), &[]));
    }

    /// CLI 通道的完整生命周期：签发 → 幂等 → 鉴权 → 吊销 → 轮换。
    ///
    /// 它是**全库单例**，所以这一个用例独占它（别的用例不碰）。
    #[tokio::test]
    async fn cli_grant_lifecycle() {
        let db = db().await;
        // 清场：上一轮的残留（自动 + 人工）都吊销
        for grant in list_cli_grants(&db).await.expect("读失败") {
            revoke_cli_grant(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None,
                },
                &grant.id,
            )
            .await
            .expect("清场失败");
        }
        assert!(list_cli_grants(&db).await.expect("读失败").is_empty());

        // 自动授权：每次轮换换一枚新的，旧的立刻失效，且不堆积有效行
        let cidrs = vec!["10.0.0.5/8".to_string(), "::1".to_string()];
        let first = rotate_auto_cli_grant(&db, &cidrs).await.expect("轮换失败");
        assert_eq!(first.expose().len(), 64);

        let grants = list_cli_grants(&db).await.expect("读失败");
        assert_eq!(grants.len(), 1, "自动授权只有一条");
        assert!(grants[0].auto_created);
        assert_eq!(grants[0].allowed_cidrs, vec!["10.0.0.0/8", "::1/128"]);

        let second = rotate_auto_cli_grant(&db, &cidrs)
            .await
            .expect("再次轮换失败");
        assert!(
            authenticate(&db, &first).await.expect("校验失败").is_none(),
            "轮换后旧令牌必须失效"
        );
        let authed = authenticate(&db, &second)
            .await
            .expect("校验失败")
            .expect("新令牌应通过");
        assert!(authed.user.is_none(), "cli 通道不属于任何账号");
        assert_eq!(authed.kind, "cli");
        assert!(
            !authed.expires_at.is_empty(),
            "cli 通道也有过期时间（签发时给 100 年），不靠「可为空」表示长期"
        );
        assert_eq!(authed.allowed_cidrs, vec!["10.0.0.0/8", "::1/128"]);
        assert_eq!(
            list_cli_grants(&db).await.expect("读失败").len(),
            1,
            "轮换不得让有效行堆积"
        );

        // 人工授权：与自动的并存，排在后面
        let (id, manual) = create_cli_grant(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &["192.168.1.0/24".to_string()],
        )
        .await
        .expect("创建失败");
        let grants = list_cli_grants(&db).await.expect("读失败");
        assert_eq!(grants.len(), 2);
        assert!(grants[0].auto_created, "自动的排前面");
        assert!(!grants[1].auto_created);
        assert_eq!(
            authenticate(&db, &manual)
                .await
                .expect("校验失败")
                .expect("人工令牌应通过")
                .allowed_cidrs,
            vec!["192.168.1.0/24"]
        );
        // 启动时的核对只认「托管那条」：人工创建的不算
        assert!(
            is_valid_auto_cli_token(&db, &second).await.expect("查失败"),
            "托管令牌应判为有效"
        );
        assert!(
            !is_valid_auto_cli_token(&db, &manual).await.expect("查失败"),
            "人工创建的不算托管凭据"
        );

        // 吊销人工那条不能影响自动的；重复吊销幂等
        assert!(
            revoke_cli_grant(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &id
            )
            .await
            .expect("吊销失败")
        );
        assert!(
            authenticate(&db, &manual)
                .await
                .expect("校验失败")
                .is_none()
        );
        assert!(
            authenticate(&db, &second)
                .await
                .expect("校验失败")
                .is_some(),
            "吊销人工授权不得影响 ctl 托管的那条"
        );
        assert!(
            !revoke_cli_grant(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &id
            )
            .await
            .expect("重复吊销"),
            "已吊销的再吊销应返回 false"
        );

        // 提示确认标记：全局一条，签发新凭据时被清掉
        assert_cli_ack_cleared_by_issue(&db).await;

        // 清理：别把有效行留给其他用例
        for grant in list_cli_grants(&db).await.expect("读失败") {
            revoke_cli_grant(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None,
                },
                &grant.id,
            )
            .await
            .expect("清理失败");
        }
        // 全部吊销后，托管的也不再算有效（下次启动会重签）
        assert!(
            !is_valid_auto_cli_token(&db, &second).await.expect("查失败"),
            "吊销后托管令牌必须判为无效"
        );
    }

    /// 「已确认过提示」落在 `settings` 里（全局一个），签发新凭据时被清掉。
    ///
    /// 与 `cli_grant_lifecycle` 共用同一个全局键，所以放在那个用例里做，
    /// 不另开并行用例——否则两边互相清标记。
    async fn assert_cli_ack_cleared_by_issue(db: &DatabaseConnection) {
        crate::settings::set_cli_ack(db).await.expect("确认失败");
        assert!(
            crate::settings::cli_ack_at(db)
                .await
                .expect("读失败")
                .is_some(),
            "确认后应留下时间戳"
        );
        rotate_auto_cli_grant(db, &[]).await.expect("签发失败");
        assert!(
            crate::settings::cli_ack_at(db)
                .await
                .expect("读失败")
                .is_none(),
            "重签后确认标记必须被清掉"
        );

        crate::settings::set_cli_ack(db).await.expect("确认失败");
        let _ = create_cli_grant(
            db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &[],
        )
        .await
        .expect("创建失败");
        assert!(
            crate::settings::cli_ack_at(db)
                .await
                .expect("读失败")
                .is_none(),
            "新建人工授权后确认标记也必须清掉"
        );
    }
}
