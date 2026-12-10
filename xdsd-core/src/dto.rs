//! 管理面对外契约：HTTP API 与 CLI 共用的请求/响应类型。
//!
//! 这些类型是**对外契约**，与内部结构体刻意分开：内部字段随实现调整，而 JSON
//! 字段一旦发布就要兼容旧客户端。
//!
//! 三条约定：
//! - 序列化统一 `camelCase`；
//! - **不跳过空值**：`nickname: null` 比缺字段更好判断；
//! - TypeScript 绑定由 ts-rs 生成到 `xdsd-web/types/bindings.ts`
//!   （目录来自 `.cargo/config.toml` 的 `TS_RS_EXPORT_DIR`），`cargo test` 时写盘。
//!

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// 账号对外视图。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UserView {
    pub id: String,
    pub email: String,
    pub nickname: Option<String>,
    /// UTC，RFC3339
    pub last_logged_at: Option<String>,
    pub last_logged_ip: Option<String>,
    pub user_agent: Option<String>,
}

/// 账号级设置（`users.settings` 里我们认识的字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UserSettings {
    /// `zh-CN` / `en-US`；`null` = 没选过，界面跟浏览器语言
    pub language: Option<String>,
    /// 是否同意用邮箱接收系统通知；`null` = 还没问过（与 `false` 不同）
    pub notify_email: Option<bool>,
}

/// 单个偏好项的取值。
///
/// **只允许标量**：这一列是给人看的配置，嵌对象/数组会让「读某项」变成一场
/// schema 谈判。类型与键一一对应，由存储层校验（语言是字符串、开关是布尔）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(untagged)]
#[ts(export, export_to = "bindings.ts")]
pub enum SettingValue {
    Bool(bool),
    Text(String),
}

/// `PUT /api/v1/auth/settings/{key}`：改**单个**偏好项。
///
/// 一次只动一个键——偏好都是独立小项
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SetSettingRequest {
    pub value: SettingValue,
}

/// 单个偏好项的值；`value` 为 `null` 表示这一项没设（回到默认）。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SettingView {
    pub key: String,
    pub value: Option<SettingValue>,
}

/// WebSocket 连接票据：客户端拿它去握手，服务端验票后把连接绑到这条会话上。
///
/// 短寿命（分钟级）且**不落库**——它是会话 id 的限时签名，撤销会话即失效。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WsTicketView {
    pub ticket: String,
    /// 有效秒数（从下发那一刻算），到点重新要一张
    pub expires_in: i64,
}

/// `PUT /api/v1/settings/{key}`：改一条系统设置。值按该键的定义校验
/// （类型、范围、长度、枚举），不合规回 400 `invalid_value`。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UpdateSettingRequest {
    /// 标量：布尔 / 整数 / 字符串（类型对不对由该键的定义说了算）
    #[ts(type = "boolean | number | string")]
    pub value: serde_json::Value,
}

/// `GET /api/v1/settings/public`：`public = true` 的系统设置（免登录可读）。
///
/// 只给键值本身：值就是库里的 jsonb（字符串/布尔/数字/对象原样），前端按 key 取用，
/// 不用再猜类型。加密主密钥这类键无论库里怎么标都不会出现在这里。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PublicSettings {
    /// 键 → 标量值。**不给 `any`**：设置项的值只可能是布尔/整数/字符串三种，
    /// 用联合类型前端还能收敛，`any` 则等于放弃检查。
    #[ts(type = "Record<string, boolean | number | string>")]
    pub settings: std::collections::BTreeMap<String, serde_json::Value>,
}

/// `PUT /api/v1/auth/profile`：改自己的展示名。`null` / 空串 = 不设昵称。
#[derive(Debug, Default, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UpdateProfileRequest {
    #[serde(default)]
    pub nickname: Option<String>,
}

/// `POST /api/v1/auth/password`：自助改口令。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ChangePasswordRequest {
    /// 当前口令：自己改自己的，必须证明是本人
    pub current_password: String,
    pub new_password: String,
}

/// 头像的访问地址。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AvatarView {
    pub url: String,
}

/// 登录第一步：邮箱 + 口令。浏览器与 CLI / CI 共用同一份校验。
///
/// 浏览器拿到 [`LoginResponse::Done`] 才算登录成功；`/auth/token` 这类非交互通道
/// 直接把 `totpCode` 一起带上，省掉一次往返。
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct LoginRequest {
    /// 账号即邮箱，大小写不敏感
    pub email: String,
    pub password: String,
    /// 两步验证码（6 位 TOTP 或恢复码）。不带的后果见 `LoginResponse` 的 `stage`。
    #[serde(default)]
    #[ts(optional)]
    pub totp_code: Option<String>,
    pub user_agent: Option<String>,
}

/// 登录第二步：拿第一步得到的票据 + 验证码换会话。
///
/// 「保持登录」只在**这一步**出现：只有通过了第二因子，长时效令牌才发得出去。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct TotpLoginRequest {
    pub ticket: String,
    /// 6 位 TOTP 或恢复码
    pub code: String,
    /// 保持登录的小时数；缺省 / `null` = 按默认会话时长。
    ///
    /// 超过上限按上限签发（不报错）：申请方多填了不该导致登录失败。
    #[serde(default)]
    #[ts(optional)]
    pub keep_signed_hours: Option<u64>,
    pub user_agent: Option<String>,
}

/// 登录结果。`stage` 决定前端下一步去哪。
///
/// 三种结局互斥，**只有 `done` 才代表拿到了会话**：另外两种只给一张短票据，
/// 令牌要等验证码验过才签发。
///
/// 载荷用独立的类型而不是内联字段：枚举上只能写一个 `rename_all`（它管的是
/// 变体名），内联字段就没法统一成 `camelCase` 了。
#[derive(Debug, Serialize, TS)]
#[serde(tag = "stage", rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum LoginResponse {
    /// 凭据有效且不需要第二因子：会话已经通过 `Set-Cookie` 下发
    Done(LoginDone),
    /// 这个账号绑了两步验证：拿票据去换验证码
    TotpRequired(LoginTicket),
    /// 系统强制两步验证，而这个账号还没绑定：拿票据去完成绑定
    TotpSetupRequired(LoginTicket),
}

/// 登录完成时的载荷。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct LoginDone {
    /// UTC，RFC3339
    pub expires_at: String,
    /// `session` 或 `ci`
    pub kind: String,
    pub user: UserView,
}

/// 登录还没完成：只给一张短票据。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct LoginTicket {
    pub ticket: String,
    /// 票据有效秒数
    pub expires_in: i64,
}

/// 两步验证的当前状态（只给本人看，不含种子）。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct TotpStatusView {
    /// 是否已完成绑定（绑定流程没走完为 `false`）
    pub enrolled: bool,
    /// UTC，RFC3339
    pub confirmed_at: Option<String>,
    /// 还剩多少个没用过的恢复码
    pub remaining_recovery_codes: i64,
    /// 被锁定到什么时候（UTC，RFC3339）；没锁为 `null`
    pub locked_until: Option<String>,
    /// 系统是否强制所有人绑定（只影响展示：开关打开时不允许解绑）
    pub required: bool,
}

/// 开始绑定的结果：给 Authenticator 扫的地址 + 供手抄的种子。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct TotpEnrollmentView {
    /// base32 种子（大写、无填充），只在这个响应里出现一次
    pub secret: String,
    /// `otpauth://totp/...`：前端据此本地画二维码，**不要送去任何在线二维码服务**
    pub otpauth_url: String,
}

/// `POST /auth/totp/start`：绑定第一步。带票据（登录流程中）或已登录都行。
#[derive(Debug, Default, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct StartTotpRequest {
    /// 登录第一步下发的绑定票据；从设置页主动绑定时不需要
    #[serde(default)]
    #[ts(optional)]
    pub ticket: Option<String>,
}

/// `POST /auth/totp/confirm`：绑定第二步，验一次码。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ConfirmTotpRequest {
    #[serde(default)]
    #[ts(optional)]
    pub ticket: Option<String>,
    /// 6 位验证码
    pub code: String,
}

/// 新生成的一批恢复码。**只在生成时出现一次**，之后只能重新生成。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct TotpRecoveryCodesView {
    /// 形如 `ABCDE-FGHJK`
    pub codes: Vec<String>,
}

/// `DELETE /auth/totp`：解绑。要口令 + 当前码——光有会话不足以下掉第二因子。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct DisableTotpRequest {
    pub password: String,
    /// 6 位 TOTP 或任一未用过的恢复码
    pub code: String,
}

/// `POST /auth/totp/recovery`：重新生成恢复码（旧的一批立刻作废）。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct RegenerateRecoveryRequest {
    pub password: String,
    pub code: String,
}

/// CLI / CI 的令牌响应（`POST /auth/token`）。
///
/// 令牌明文只在这个响应里出现一次，客户端负责保存；服务端只留 sha256。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct TokenResponse {
    pub token: String,
    /// UTC，RFC3339
    pub expires_at: String,
    /// `session` 或 `ci`
    pub kind: String,
    pub user: UserView,
}

/// 账号列表行：在 `UserView` 之外多带两个运维要看的列。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UserDetailView {
    pub id: String,
    pub email: String,
    pub nickname: Option<String>,
    pub disabled: bool,
    /// **派生字段**：此刻是否因登录失败过多被临时锁定
    pub locked: bool,
    /// UTC，RFC3339
    pub created_at: String,
    /// **派生字段**：此刻是否有 WebSocket 连接
    pub online: bool,
    /// **派生字段**：系统级角色 key（`admin` / `operator` / `viewer`，可以多个或没有）。
    /// 空间级角色不在这里——那是「在某个空间里是什么」，属于成员表
    pub system_roles: Vec<String>,
}

/// `PUT /api/v1/users/{key}/roles` 的响应：只回这次改动后的角色集合。
///
/// 不重复下发整份账号视图——调用方手上已经有那一行，多查一次库只为凑字段不值得。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UserRolesResponse {
    pub user_id: String,
    pub system_roles: Vec<String>,
}

/// 一条策略：对哪个对象能做什么动作。
///
/// `act` 允许 `*`（该对象的全部动作，即 `read` / `write` / `delete` / `publish`），
/// 但服务端会把它展开成逐个动作去校验创建者自己的权限——不能借通配符越边界。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PolicyRule {
    pub obj: String,
    pub act: String,
}

/// 一个角色：内置的（admin / operator / viewer）或某个空间自定义的。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct RoleView {
    pub id: String,
    pub key: String,
    pub name: String,
    pub description: Option<String>,
    /// 内置角色不能改策略、不能删
    pub builtin: bool,
    /// `null` = 全局角色
    pub namespace_id: Option<String>,
    pub policies: Vec<PolicyRule>,
}

/// `GET /api/v1/namespaces/{ns}/roles`：这个空间能用的角色（自己的在前，全局的在后）。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct RoleListResponse {
    pub roles: Vec<RoleView>,
}

/// `POST /api/v1/namespaces/{ns}/roles`：建一个空间自定义角色并设策略。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreateRoleRequest {
    /// 空间内唯一；只用字母数字与 `-` `_`
    pub key: String,
    pub name: String,
    pub description: Option<String>,
    pub policies: Vec<PolicyRule>,
}

/// `PUT /api/v1/namespaces/{ns}/roles/{id}/policies`：覆写一个自定义角色的策略。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SetRolePoliciesRequest {
    pub policies: Vec<PolicyRule>,
}

/// `PUT /api/v1/users/{key}/roles` 与 `PUT .../members/{user}/roles`：整体替换角色。
///
/// 整体替换而不是增删：角色是「这个人是谁」的集合，界面上是勾选框，提交的就是终态。
/// 传空数组等于收回全部——系统级会被「不能自降权」拦住，空间级等于把人移出去。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SetRolesRequest {
    /// 角色 key。系统级只认内置三项；空间级还认该空间的自定义角色
    pub roles: Vec<String>,
}

/// `POST /api/v1/namespaces/{ns}/members`：把一个账号加进空间（或改他的角色）。
///
/// `user` 收邮箱或账号 id——命令行里两种写法都常见；`role` 是角色 key（admin / operator / viewer）。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AddMemberRequest {
    pub user: String,
    pub role: String,
}

/// 一个空间成员：账号信息 + 在这个空间里的角色。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct MemberView {
    pub user_id: String,
    pub email: String,
    pub nickname: Option<String>,
    pub roles: Vec<String>,
}

/// `GET /api/v1/namespaces/{ns}/members`
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct MemberListResponse {
    pub members: Vec<MemberView>,
}

/// `GET /api/v1/users`
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UserListResponse {
    pub users: Vec<UserDetailView>,
}

/// `POST /api/v1/users`
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreateUserRequest {
    pub email: String,
    #[serde(default)]
    pub nickname: Option<String>,
    pub password: String,
}

/// `POST /api/v1/users/{key}/password`
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct NewPasswordRequest {
    pub password: String,
}

/// `POST /api/v1/users/{key}/state`
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SetStateRequest {
    pub disabled: bool,
}

/// `POST /api/v1/client-events`：前端错误上报。
///
/// **只要分类，不要正文**：错误消息里可能带用户输入、配置片段甚至令牌，
/// 把原文收进监控系统等于自己造一个数据泄露面。这里能提供的只有「哪一类错误、
/// 在哪个页面」——刚好够判断「是不是这次发布搞坏了某个页面」。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ClientErrorRequest {
    /// `error` / `rejection` / `boundary`
    pub kind: String,
    /// 错误类型名（`TypeError`、`ChunkLoadError`…）；拿不到就 `unknown`
    pub name: String,
    /// 出问题的页面路径（不含查询串）
    pub route: String,
}

/// `GET /api/v1/stats` 与 `/namespaces/{ns}/stats` 的响应。
///
/// **全部来自进程内存**，所以有两个必然的性质：`uptimeSecs` 是「自本次启动以来」，
/// 多副本时各进程一份。没有绝对时间戳——相对秒数省掉时区与时钟偏差的麻烦。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct StatsView {
    /// 进程已运行秒数
    pub uptime_secs: u64,
    /// 当前打开的 ADS 流
    pub ads_streams: i64,
    /// 当前打开的管理面 WebSocket 连接数
    pub ws_connections: i64,
    /// 已下发的 DiscoveryResponse 总数
    pub ads_responses: u64,
    /// 客户端确认（ACK）次数
    pub ads_acks: u64,
    /// 客户端拒收（NACK）次数
    pub ads_nacks: u64,
    /// 已下发的资源字节数
    pub ads_response_bytes: u64,
    /// 当前实例总数
    pub instances: i64,
    /// HTTP 请求总数
    pub http_requests: u64,
    /// 快照刷新成功次数
    pub snapshot_refreshed: u64,
    /// 快照因骤降被拒次数
    pub snapshot_rejected: u64,
    /// 快照连续被拒后强制应用次数
    pub snapshot_forced: u64,
    /// 快照读取失败次数
    pub snapshot_read_failed: u64,
    /// 快照刷新平均耗时（毫秒；没有样本时 0）
    pub snapshot_avg_ms: f64,
    /// 暂停期间被压下的推送次数
    pub push_suppressed: u64,
    /// 推送回执平均延迟（毫秒；没有样本时 0）
    pub push_ack_avg_ms: f64,
    /// 当前是否处于推送暂停
    pub push_paused: bool,
    /// 数据库连接池当前连接数
    pub db_pool_size: i64,
    /// 数据库连接池空闲连接数
    pub db_pool_idle: i64,
    /// 数据库连接池上限
    pub db_pool_max: i64,
    /// 进程常驻内存（字节；采样失败时为 0）
    pub process_rss_bytes: i64,
    /// 推送回执（按空间与资源类型）
    pub push: Vec<PushStatView>,
    /// HTTP 请求计数（按路由模板与状态码）
    pub http: Vec<HttpStatView>,
    /// 错误计数（按类别 / 代码 / 位置 / 空间）
    pub errors: Vec<ErrorStatView>,
    /// 资源构建质量计数（按空间与问题类型）
    pub quality: Vec<QualityStatView>,
}

/// 一条资源构建质量计数。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct QualityStatView {
    pub namespace_id: String,
    /// `invalidEndpoints` / `duplicateEndpoints` / `tagVariantsTruncated` / `nameCollisions`
    pub kind: String,
    pub count: u64,
}

/// 一组推送回执。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PushStatView {
    pub namespace_id: String,
    /// 资源类型：`listener` / `route` / `cluster` / `endpoint` / `other`
    pub kind: String,
    pub acked: u64,
    pub nacked: u64,
}

/// HTTP 计数。`route` 是模板（`/api/v1/namespaces/{ns}/configs`），不是真实路径。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct HttpStatView {
    pub route: String,
    pub status: String,
    pub count: u64,
}

/// 一次错误的计数。**没有错误原文**：这里只放能分类的类别、代码与位置。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ErrorStatView {
    /// `http` / `push` / `snapshot` / `db` / `invariant` / `client`
    pub kind: String,
    /// 有限枚举：状态码、SQLSTATE 类别、静态原因名
    pub code: String,
    /// 发生位置：路由模板或操作名
    pub op: String,
    pub namespace_id: Option<String>,
    pub count: u64,
    /// 距离最近一次出现过了多少秒
    pub last_seen_secs: u64,
}

/// `GET /api/v1/auth/sessions`：本人的登录会话列表。
///
/// **只看自己的**：路径里没有账号参数，服务端按当前凭据的 `user_id` 过滤。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SessionListView {
    pub sessions: Vec<SessionItemView>,
}

/// 一条会话（或一枚 CI 令牌）。
///
/// `kind`：`session` = 浏览器登录（Cookie），`ci` = 用 `POST /auth/token` 换出来的
/// 长期令牌。两者都是「谁在用什么设备访问」，所以放在一张表里管。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SessionItemView {
    pub id: String,
    pub kind: String,
    /// 来源：`browser` / `cli` / `ci`。只用于排查「这些令牌是谁换的」，不参与鉴权。
    pub client: String,
    /// UTC，RFC3339
    pub created_at: String,
    /// 最近一次带着这条凭据发请求的时间；从未用过为 `null`
    pub last_used_at: Option<String>,
    /// UTC，RFC3339
    pub expires_at: String,
    /// 登录时的直连对端地址（不带掩码）
    pub client_ip: Option<String>,
    /// 浏览器 UA 原文；可能为空
    pub user_agent: Option<String>,
    /// 是不是**当前这条**凭据（前端据此把它标出来，避免「下线自己」下错行）
    pub current: bool,
}

/// `GET /api/v1/auth/session` 的响应：当前凭据对应的账号。
///
/// `user` 为 `null` 表示这是 CLI 通道授权（`kind = "cli"`）——它不是某个人，
/// 浏览器不会走到这里（浏览器只会拿到 `session` 令牌）。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SessionResponse {
    pub user: Option<UserView>,
    pub kind: String,
    /// UTC，RFC3339
    pub expires_at: String,
    /// 账号级偏好；`user` 为 `null`（CLI 通道）时也恒为 `null`
    pub settings: Option<UserSettings>,
    /// 头像元数据；没设过头像为 `null`（CLI 通道同理）
    pub avatar: Option<AvatarView>,
    /// 调用者的有效权限，前端据此隐藏/禁用按钮（服务端仍然每个请求都判一遍）
    pub permissions: Permissions,
    /// WebSocket 连接票据：**只有真人会话才有**（CLI 通道为 `null`）。
    /// 前端拿它去 `GET /api/ws?ticket=...` 握手，连接到点后重连时重新要一张。
    pub ws: Option<WsTicketView>,
}

/// 有效权限。
///
/// 元素是 `"obj:act"` 的扁平串（如 `"config:write"`、`"namespace:*"`），按作用域分组：
/// `system` 是系统级，`namespaces` 是「空间 id → 该空间内的权限」。
///
/// **这不是安全边界**，只是 UI 提示：真正的判定在每个请求上按空间绑定做，
/// 前端漏判最多是多发一次请求然后拿到 404。
#[derive(Debug, Clone, Default, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct Permissions {
    /// 系统级权限（空间级判定不看它）
    pub system: Vec<String>,
    /// 空间 id → 该空间内的权限
    pub namespaces: std::collections::HashMap<String, Vec<String>>,
}

/// `GET /api/v1/auth/cli`：CLI 通道授权列表。
///
/// **不含令牌明文**——库里只有 sha256，明文只在签发那一刻返回过一次。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CliGrantList {
    pub grants: Vec<CliGrantView>,
    /// 当前登录用户是否已确认过「CLI 授权已开启」的提示
    pub acknowledged: bool,
}

/// 一条 CLI 通道授权。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CliGrantView {
    pub id: String,
    /// `true` = ctl 托管（每次启动轮换）；`false` = 人工创建给某台机器用
    pub auto_created: bool,
    /// 允许的来源网段；空 = 不限
    pub allowed_cidrs: Vec<String>,
    /// UTC，RFC3339
    pub created_at: String,
    /// UTC，RFC3339；从未用过为 `null`
    pub last_used_at: Option<String>,
}

/// `POST /api/v1/auth/cli` 的请求体：人工创建一条授权。
#[derive(Debug, Default, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreateCliGrantRequest {
    /// 允许的来源网段；缺省或 `[]` = 不限
    #[serde(default)]
    pub allowed_cidrs: Option<Vec<String>>,
}

/// `POST /api/v1/auth/cli` 的响应：明文只在这里出现一次。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreateCliGrantResponse {
    pub id: String,
    pub token: String,
    pub allowed_cidrs: Vec<String>,
}

/// `DELETE /api/v1/namespaces/{id}` 的响应：作业已受理，去轮询进度。
///
/// 删除是长动作（等数据面收敛 + 清注册数据），同步 HTTP 既容易撞超时又看不到
/// 进度，所以接口只负责建作业；每一步的结果都在 `GET .../deletion` 里。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct NamespaceDeleteAccepted {
    pub job: NamespaceDeletionView,
}

/// 一次删除作业的进度。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct NamespaceDeletionView {
    pub id: String,
    pub namespace_id: String,
    pub namespace_name: String,
    /// `planned` = 等数据面收敛；`forced` = 不等
    pub mode: String,
    /// `queued` / `marking` / `waiting_data_plane` / `purging_redis` / `purging_db`
    /// / `done` / `degraded` / `failed`
    pub phase: String,
    pub finished: bool,
    /// 一共几步（删除开始时就排好，客户端据此算还剩多少）
    pub steps_total: u32,
    /// 已完成或降级的步数
    pub steps_done: u32,
    pub steps: Vec<DeletionStep>,
    /// 失败原因；`degraded` / `failed` 才有
    pub error: Option<String>,
    /// UTC，RFC3339
    pub started_at: String,
    /// UTC，RFC3339
    pub updated_at: String,
    /// UTC，RFC3339；未结束为 `null`
    pub finished_at: Option<String>,
}

/// 删除作业里的一步。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct DeletionStep {
    /// `mark_deleting` / `wait_data_plane` / `purge_redis` / `purge_db`
    pub name: String,
    /// `pending` / `running` / `done` / `degraded` / `failed`
    pub state: String,
    /// 人看的说明：删了多少键、多少条配置、超时多久
    pub detail: Option<String>,
    /// 耗时毫秒
    pub ms: Option<u64>,
}

/// 空间视图（管理台列表用）。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct NamespaceView {
    pub id: String,
    pub name: String,
    /// `active` / `disabling` / `deleting`
    pub status: String,
    pub is_default: bool,
    /// 注册准入约束（标签表达式）；`null` / 空 = 不限制。
    /// tags 由客户端自报，只防误配置，不是鉴权。
    pub selector: Option<String>,
    /// 空间级版本（微秒时间戳），随任何治理写操作前进
    pub version: i64,
    /// 推送闸门：`true` 时只记账不推送
    pub push_paused: bool,
}

/// `GET /api/v1/namespaces`
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct NamespaceListResponse {
    pub namespaces: Vec<NamespaceView>,
}

/// `PATCH /api/v1/namespaces/{id}`：编辑空间元数据。
///
/// `name` / `selector` 都可选；省略 = 不变。selector 传空串表示清空（不限制）。
/// selector 是注册准入约束：之后的 Join/Register 必须满足；已有实例不迁移。
/// 标签是客户端自报，因此它只防误配置/版本入错空间，不是鉴权边界。
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UpdateNamespaceRequest {
    #[serde(default)]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub selector: Option<String>,
}

/// `POST /api/v1/namespaces`
#[derive(Debug, Clone, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreateNamespaceRequest {
    /// `[a-z0-9-]{1,32}`
    pub name: String,
    /// 注册准入约束（可选）；Join/Register 的 tags 必须满足
    pub selector: Option<String>,
}

/// 一条数据面凭证（代理 / SDK 连 xDS 端口用）。
///
/// 绑定空间、只存哈希：这里永远不出现明文，`hint` 是明文前 8 位，用于辨识。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ProxyTokenView {
    pub id: String,
    pub name: String,
    /// 明文前 8 位十六进制
    pub hint: String,
    pub created_by: String,
    /// UTC，RFC3339
    pub created_at: String,
    /// UTC，RFC3339；从未用过为 `null`
    pub last_used_at: Option<String>,
    /// UTC，RFC3339；`null` = 长期有效
    pub expires_at: Option<String>,
    /// UTC，RFC3339；`null` = 未吊销
    pub revoked_at: Option<String>,
}

/// `GET /api/v1/namespaces/{ns}/tokens`
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ProxyTokenListResponse {
    pub tokens: Vec<ProxyTokenView>,
}

/// `POST /api/v1/namespaces/{ns}/tokens` 的请求体。
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct IssueProxyTokenRequest {
    /// 人给的标识，同空间唯一
    pub name: String,
    /// UTC RFC3339；缺省 = 长期有效，靠吊销退役
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// `POST /api/v1/namespaces/{ns}/tokens` 的响应：明文只在这里出现一次。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct IssueProxyTokenResponse {
    pub id: String,
    pub name: String,
    /// 明文令牌，客户端负责保存（服务端只有 sha256）
    pub token: String,
    pub hint: String,
    pub expires_at: Option<String>,
}

/// 事件目录里的上下文变量说明（定义随代码清单出）。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WebhookHookVariable {
    pub name: String,
    pub description: String,
}

/// 事件目录的单条定义（代码清单，库里不存）。新建 / 编辑 hook 时从这里
/// 选事件，选中后按 `variables` 展示该事件可用的上下文变量。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WebhookEventDef {
    /// 事件类型字符串
    pub key: String,
    pub name: String,
    pub description: String,
    /// 默认冷却时间（秒），新建表单的建议值
    pub default_cooldown_secs: u32,
    /// 模板可用的上下文变量
    pub variables: Vec<WebhookHookVariable>,
}

/// 自定义请求头的键值对（页面按行编辑，顺序即展示顺序）。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WebhookHookHeader {
    pub name: String,
    pub value: String,
}

/// 解析后的 hook 配置：页面表单直接回填，不用前端带 YAML 解析器。
/// 解析失败时 `parse_error` 有值、其余字段取缺省。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WebhookHookConfigView {
    /// 回调地址；空串 = 未配置
    pub url: String,
    /// GET / POST / PUT
    pub method: String,
    pub headers: Vec<WebhookHookHeader>,
    pub follow_redirects: bool,
    pub max_redirects: u32,
    /// 冷却时间（秒）；`null` = 用 hook 默认值
    pub cooldown_secs: Option<u32>,
    /// 请求体模板；`null` = 事件 JSON 原文
    pub body: Option<String>,
    /// 定义解析失败的原因（能解析时为 `null`）
    pub parse_error: Option<String>,
}

/// 一条投递记录（页面展示用）。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WebhookDeliveryView {
    pub id: String,
    /// 事件类型
    pub event: String,
    /// `pending` / `delivered` / `failed`
    pub status: String,
    /// 已尝试次数
    pub attempts: u32,
    /// 冷却窗口内合并的事件次数
    pub occurrences: u32,
    /// 对端返回的 HTTP 状态码；连不上时为 `null`
    pub http_code: Option<i32>,
    /// 最近一次失败的原因
    pub last_error: Option<String>,
    /// 入队时刻，UTC RFC3339
    pub created_at: String,
    /// 下次可被领取的时刻（退避时前移）
    pub next_attempt_at: String,
    /// 成功投递的时刻
    pub delivered_at: Option<String>,
}

/// `GET /api/v1/webhook-hooks/{id}/deliveries` 的响应。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WebhookDeliveryListResponse {
    pub deliveries: Vec<WebhookDeliveryView>,
}

/// `POST /api/v1/webhook-hooks/{id}/state` 的请求体：只切开关，不碰配置。
#[derive(Debug, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WebhookHookStateRequest {
    pub disabled: bool,
}

/// 系统级 hook 视图（全局 hook，一行一条用户创建的订阅）。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WebhookHookView {
    pub id: String,
    pub name: String,
    /// 订阅的事件类型集合
    pub events: Vec<String>,
    pub created_by: String,
    /// UTC，RFC3339
    pub created_at: String,
    /// UTC，RFC3339
    pub updated_at: String,
    /// UTC，RFC3339；`null` = 启用
    pub disabled_at: Option<String>,
    /// UTC，RFC3339；最近一次成功投递（模拟发送不计入）
    pub last_triggered_at: Option<String>,
    /// 最近一条投递记录（不论成败）；`null` = 还没投过
    pub last_delivery: Option<WebhookDeliveryView>,
    /// 当前配置（YAML 原文），高级场景直接看/改原文
    pub definition: String,
    /// 解析后的结构化配置，表单回填用
    pub config: WebhookHookConfigView,
}

/// `GET /api/v1/webhook-hooks`：hook 列表 + 事件目录（编辑表单用）。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WebhookHookListResponse {
    pub hooks: Vec<WebhookHookView>,
    pub events: Vec<WebhookEventDef>,
}

/// `POST /api/v1/webhook-hooks` 的响应：secret 只在这里出现一次。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreateWebhookHookResponse {
    #[serde(flatten)]
    pub hook: WebhookHookView,
    /// HMAC 签名密钥，客户端负责保存
    pub secret: String,
}

/// `POST /api/v1/webhook-hooks` 的请求体：结构化字段，后端负责序列化成
/// 规范 YAML 落库（前端不引 YAML 依赖）。
#[derive(Debug, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreateWebhookHookRequest {
    pub name: String,
    /// 订阅的事件类型；至少一个
    pub events: Vec<String>,
    /// 回调地址；空串 = 未配置（保存合法但投递按失败记账）
    pub url: String,
    /// GET / POST / PUT
    pub method: String,
    #[serde(default)]
    pub headers: Vec<WebhookHookHeader>,
    #[serde(default = "default_true_ts")]
    pub follow_redirects: bool,
    #[serde(default = "default_max_redirects_ts")]
    pub max_redirects: u32,
    /// 冷却时间（秒）；`null` = 用事件目录默认值
    pub cooldown_secs: Option<u32>,
    /// 请求体模板；`null` = 事件 JSON 原文
    pub body: Option<String>,
}

/// `PUT /api/v1/webhook-hooks/{id}` 的请求体。名称可改，撞已有名称报
/// 409。
#[derive(Debug, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UpdateWebhookHookRequest {
    pub name: String,
    pub events: Vec<String>,
    pub url: String,
    pub method: String,
    #[serde(default)]
    pub headers: Vec<WebhookHookHeader>,
    #[serde(default = "default_true_ts")]
    pub follow_redirects: bool,
    #[serde(default = "default_max_redirects_ts")]
    pub max_redirects: u32,
    /// 冷却时间（秒）；`null` = 用事件目录默认值
    pub cooldown_secs: Option<u32>,
    /// 请求体模板；`null` = 事件 JSON 原文
    pub body: Option<String>,
    /// 启用开关
    pub disabled: bool,
}

/// `POST /api/v1/webhook-hooks/{id}/test` 的请求体：在 hook 订阅的事件里
/// 选一个，用它的样例上下文发送。
#[derive(Debug, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WebhookHookTestRequest {
    pub event: String,
}

fn default_true_ts() -> bool {
    true
}

fn default_max_redirects_ts() -> u32 {
    3
}

/// `POST /api/v1/webhook-hooks/{id}/test` 的响应。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct WebhookHookTestResponse {
    pub ok: bool,
    /// 失败原因（curl 退出码解释 + stderr 摘要）
    pub error: Option<String>,
    /// 对端返回的 HTTP 状态码；连不上时为 `null`
    pub http_code: Option<i32>,
    /// 模板里引用了、但这个事件没有的变量（渲染时替换成空串）
    pub missing_vars: Vec<String>,
    /// 样例上下文代入后的完整命令，页面复制用
    pub command: String,
}

/// `POST /api/v1/namespaces/{ns}/webhooks/{id}/secret` 的响应。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct RotateWebhookSecretResponse {
    pub secret: String,
}

/// 一条业务配置的对外视图。
///
/// 没有草稿/发布两态：`source` 就是当前生效的内容，写入即生效（`rev` 做乐观锁）。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ConfigView {
    pub id: String,
    pub namespace_id: String,
    /// 管理标识，空间内唯一
    pub key: String,
    /// 当前内容，YAML 原文
    pub source: String,
    /// 内容修订号，编辑时带回做乐观锁
    pub rev: i64,
    /// 生效起始时刻（UTC RFC3339）。等于写入时刻 = 立即生效；晚于当前 = 到点才生效
    pub published_at: String,
    /// 是否还没到生效时刻（定时生效中）。这类配置对使用侧同样隐身
    pub pending: bool,
    /// 到期时刻（UTC RFC3339）；`null` = 永不过期
    pub expires_at: Option<String>,
    /// 是否已到期。到期后它**对使用侧隐身**（不再参与翻译与合并），
    /// 但行不删——管理面照常列出并标注，好让人续期或提前删掉
    pub expired: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// `GET /api/v1/namespaces/{ns}/configs`
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ConfigListResponse {
    pub configs: Vec<ConfigView>,
}

/// `POST /api/v1/namespaces/{ns}/configs`
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreateConfigRequest {
    /// 完整 YAML 原文：必须恰好一个根键，那个键就是这份配置的名字
    #[serde(default)]
    pub source: String,
    /// 生效起始时刻（UTC RFC3339）；不传 = 立即生效。可设未来时刻做定时生效
    #[serde(default)]
    pub published_at: Option<String>,
    /// 到期时刻（UTC RFC3339）；不传或 `null` = 永不过期。必须晚于当前时刻
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// `POST /api/v1/namespaces/{ns}/configs/{id}/window`：设置生效窗口的两端。
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SetWindowRequest {
    /// 生效起始时刻；`null` 或缺省 = 立即生效
    #[serde(default)]
    pub published_at: Option<String>,
    /// 到期时刻；`null` = 取消过期（永不过期）
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// `PUT /api/v1/namespaces/{ns}/configs/{id}`：整体替换内容，直接生效。
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UpdateConfigRequest {
    /// 完整 YAML 原文。改内容里的根键就等于改名，引用它的组合成员会被同步更新
    pub source: String,
    /// 客户端读到的 `rev`；不一致返回 409
    pub rev: i64,
}

/// 版本历史里的一条（不含内容，列表用）。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ConfigVersionSummary {
    /// 该次发布时的空间版本（微秒时间戳）
    pub version: i64,
    /// 这一行是回滚产生的时，指向被回滚到的历史版本
    pub rolled_back_from: Option<i64>,
    /// 该版本写入的时刻，UTC RFC3339
    pub created_at: String,
}

/// 版本历史列表。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ConfigVersionListResponse {
    pub versions: Vec<ConfigVersionSummary>,
}

/// 单条版本（含当时的 YAML 原文）。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ConfigVersionView {
    pub version: i64,
    pub rolled_back_from: Option<i64>,
    pub created_at: String,
    pub source: String,
}

/// 两份配置的结构化差异。
///
/// `changes` 的形状由 `xdsd_core::diff::Change` 决定，这里只是包了一层并标出
/// 比较的两端，方便前端显示「从 A 到 B 改了什么」。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ConfigDiffResponse {
    /// `from` 端：版本号，或 `current`（当前值）
    pub from: String,
    /// `to` 端：版本号，或 `current`（当前值）
    pub to: String,
    #[ts(
        type = "{ path: string; kind: 'added' | 'removed' | 'changed'; from: unknown | null; to: unknown | null }[]"
    )]
    pub changes: Vec<crate::diff::Change>,
}

/// `POST /api/v1/namespaces/{ns}/configs/{id}/rollback`
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct RollbackRequest {
    /// 要回滚到的历史版本号
    pub version: i64,
}

/// `POST /.../rollback` 的响应：新的发布态与本次分配的新版本号。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct RollbackResponse {
    pub config: ConfigView,
    /// 回滚产生的新版本号（不是被回滚到的那个）
    pub version: i64,
    /// 被回滚到的历史版本号
    pub rolled_back_from: i64,
}

/// 一条组合配置的对外视图。
///
/// 组合是纯关系单元：只按 key 引用成员、按 `position` 顺序拼接成一份产出，
/// 不持有内容，直接生效无草稿（`rev` 做编辑乐观锁）。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CombinedView {
    pub id: String,
    pub namespace_id: String,
    /// 管理标识，空间内唯一（可与 base 配置同名）
    pub key: String,
    /// 最近一次关系变更时推进出的空间级版本（微秒时间戳）
    pub version: i64,
    /// 关系修订号，编辑时带回做乐观锁
    pub rev: i64,
    /// 禁用时刻（UTC RFC3339）；`null` = 启用中
    pub disabled_at: Option<String>,
    /// 成员列表，按拼接顺序。悬空/过期的成员保留并带状态——管理面要能看见
    pub members: Vec<CombinedMemberView>,
    pub created_at: String,
    pub updated_at: String,
}

/// 组合成员的对外视图：`state` 标出该成员当前能否参与拼接。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CombinedMemberView {
    pub key: String,
    /// `active` 参与拼接；`expired` 存在但已到期；`missing` 已删除或从未存在
    pub state: String,
}

/// `GET /api/v1/namespaces/{ns}/combined`
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CombinedListResponse {
    pub combineds: Vec<CombinedView>,
}

/// `POST /api/v1/namespaces/{ns}/combined`
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreateCombinedRequest {
    pub key: String,
    /// 成员 base 配置的 key 列表，顺序即拼接顺序；可为空
    #[serde(default)]
    pub members: Vec<String>,
}

/// `PUT /api/v1/namespaces/{ns}/combined/{id}`：整体替换成员与顺序。
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UpdateCombinedRequest {
    /// 新 key：允许改名，同空间内唯一
    pub key: String,
    /// 客户端读到的 `rev`；不一致返回 409
    pub rev: i64,
    #[serde(default)]
    pub members: Vec<String>,
}

/// `POST /api/v1/namespaces/{ns}/combined/{id}/disable`
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SetCombinedDisabledRequest {
    pub disabled: bool,
}

/// `GET /api/v1/namespaces/{ns}/combined/{id}/resolved` 的响应。
///
/// `yaml` 是拼接产出：每个 Active 成员的内容挂到它自己的 key 名下。
/// `members` 原样带回全部成员（含被跳过的），前端据此标注缺失/过期项。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ResolvedCombinedResponse {
    pub key: String,
    /// 拼接产出的 YAML 文本；全部成员被跳过时是 `{}`。
    /// 其中的密文引用已替换成 `***`，可以直接贴给外人看
    pub yaml: String,
    /// 同上内容的结构化形态（密文同样已替换成 `***`），供前端生成各语言类型定义
    #[ts(type = "unknown")]
    pub value: serde_json::Value,
    /// 被跳过的成员 key（缺失、过期或内容异常），按成员顺序
    pub skipped: Vec<String>,
}

/// 一份策略配置的对外视图。
///
/// 草稿与发布态都在这里：草稿给编辑器用，发布态给「现在生效的是什么」用。
/// 两层版本别混——`version` 是配置层版本，xDS 的 `version_info` 是下发层。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PolicyView {
    pub id: String,
    pub namespace_id: String,
    /// 策略名，空间内唯一
    pub name: String,
    /// 草稿 YAML
    pub draft_source: String,
    /// 草稿修订号（乐观锁）
    pub draft_rev: i64,
    /// 发布态 YAML；从未发布为 `null`
    pub value_source: Option<String>,
    /// 发布态优先级（数值小优先）
    pub priority: Option<i32>,
    /// 最近一次任意变更的配置层版本；从未变更为 0
    pub version: i64,
    /// 最近一次发布/回滚的版本；禁用期间它停在最后一版——回显用这个
    pub published_version: i64,
    pub published_at: Option<String>,
    pub disabled_at: Option<String>,
    pub deleted_at: Option<String>,
    pub expires_at: Option<String>,
    pub expired: bool,
    /// 展开结果：这份策略当前命中哪些服务
    pub targets: Vec<PolicyTargetView>,
    pub created_at: String,
    pub updated_at: String,
}

/// 策略命中的一个服务。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PolicyTargetView {
    pub service_id: String,
    pub service_name: String,
    /// explicit / label / prefix / all_in_namespace
    pub matched_by: String,
}

/// 策略列表。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PolicyListResponse {
    pub policies: Vec<PolicyView>,
}

/// `POST /api/v1/namespaces/{ns}/policies`：建策略（只落草稿，不发布）。
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreatePolicyRequest {
    pub name: String,
    /// 策略 YAML，必须含 `match`
    pub source: String,
}

/// `POST /api/v1/namespaces/{ns}/policies/{id}/preview`：只读发布预演。
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PreviewPolicyRequest {
    /// 尚未保存的候选草稿
    pub source: String,
}

/// 一个 xDS 资源的预演差异。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PolicyResourceChange {
    pub resource_type: String,
    pub name: String,
    #[ts(type = "'added' | 'removed' | 'changed'")]
    pub kind: String,
}

/// 预演中实际生效的策略字段及其来源。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PolicyPreviewField {
    pub service_name: String,
    pub field: String,
    #[ts(type = "unknown")]
    pub value: serde_json::Value,
    pub policy_id: String,
    pub policy_name: String,
    pub from_draft: bool,
}

/// 资源构建过程中的数据质量摘要。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PolicyBuildReport {
    pub invalid_endpoints: usize,
    pub duplicate_endpoints: usize,
    pub tag_variants_truncated: usize,
    pub name_collisions: usize,
    pub ignored_policy_fields: usize,
    pub services_with_policy: usize,
}

/// `POST /api/v1/namespaces/{ns}/policies/{id}/preview`
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PolicyPreviewResponse {
    pub valid: bool,
    pub errors: Vec<String>,
    pub targets: Vec<PolicyTargetView>,
    pub targets_total: usize,
    pub targets_truncated: bool,
    pub effective_fields_total: usize,
    pub effective_fields_truncated: bool,
    pub effective_fields: Vec<PolicyPreviewField>,
    pub total_changes: usize,
    pub changes_truncated: bool,
    pub changes: Vec<PolicyResourceChange>,
    pub build_report: PolicyBuildReport,
}

/// `PUT /api/v1/namespaces/{ns}/policies/{id}/draft`：保存草稿。
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SavePolicyDraftRequest {
    pub source: String,
    /// 客户端读到的 `draftRev`；不一致返回 409
    pub rev: i64,
}

/// `POST /api/v1/namespaces/{ns}/policies/{id}/disable`
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SetPolicyDisabledRequest {
    pub disabled: bool,
}

/// `POST /api/v1/namespaces/{ns}/policies/{id}/rollback`
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct RollbackPolicyRequest {
    /// 要回滚到的配置层版本号
    pub version: i64,
}

/// 策略版本历史里的一条。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PolicyVersionSummary {
    pub version: i64,
    /// publish / rollback / disable / delete
    pub change_kind: String,
    pub priority: i32,
    /// 当时的展开结果快照
    #[ts(type = "{ serviceId: string; serviceName: string; matchedBy: string }[]")]
    pub targets: serde_json::Value,
    pub rolled_back_from: Option<i64>,
    pub created_at: String,
    /// 该版本的 YAML 原文
    pub source: String,
}

/// 策略版本列表。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PolicyVersionListResponse {
    pub versions: Vec<PolicyVersionSummary>,
}

/// `POST /api/v1/namespaces/{ns}/policies/{id}/publish` 的请求体（可省略）。
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PublishPolicyRequest {
    /// 客户端读到的草稿修订号；不匹配返回 409，防止并发发布互相覆盖
    #[serde(default)]
    pub rev: Option<i64>,
}

/// 一条策略在某服务上的生效情况。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct EffectiveFieldView {
    /// 字段路径，与策略 JSON 的键一致
    pub field: String,
    #[ts(type = "unknown")]
    pub value: serde_json::Value,
    pub policy_id: String,
    pub policy_name: String,
    /// 来源策略的配置层版本
    pub version: i64,
    pub priority: i32,
    /// 同样设置过该字段、但因优先级低而未生效的策略
    pub shadowed_by: Vec<String>,
}

/// 命中的一条策略（回显里的策略链）。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct EffectivePolicyRef {
    pub policy_id: String,
    pub name: String,
    pub version: i64,
    pub priority: i32,
}

/// `GET /api/v1/namespaces/{ns}/services/{id}/effective` 的响应。
///
/// `fields` 为空表示「没有任何策略设置这个服务」——不是错误，代理走默认值。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct EffectivePolicyResponse {
    pub service_id: String,
    pub service_name: String,
    /// 命中的全部策略，按生效顺序
    pub policies: Vec<EffectivePolicyRef>,
    pub fields: Vec<EffectiveFieldView>,
}

/// 审计记录视图（列表用）。
///
/// **不含 `old_value` / `new_value`**：审计只记「谁在什么时候对什么做了什么」，
/// 变更内容的明文不进列表——要查具体值，去对应的资源上按版本看。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AuditView {
    pub id: String,
    /// 受影响的**空间**；账号、角色这类全局动作没有归属空间
    pub namespace_id: Option<String>,
    pub actor: String,
    pub client_ip: Option<String>,
    /// `<资源>.<动作>`，如 `config.update`
    pub action: String,
    pub resource_type: String,
    pub resource_key: String,
    /// `ok` / `failed`
    pub result: String,
    /// 该动作推进到的配置层版本
    pub xds_version: Option<i64>,
    pub created_at: String,
}

/// `GET /api/v1/audits`：审计流水（新记录在前）。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AuditListResponse {
    pub audits: Vec<AuditView>,
    /// 还有更多。取最后一条的 `(createdAt, id)` 作为下一页的 `before` / `beforeId`
    pub has_more: bool,
}

/// `GET /api/v1/namespaces/{ns}/timeline`：跨现有数据源的空间级只读时间线。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct TimelineResponse {
    pub events: Vec<TimelineEventView>,
    pub has_more: bool,
    /// 不透明游标，包含稳定排序所需的时间、来源优先级与来源记录 id。
    pub next_cursor: Option<String>,
}

/// 时间线统一事件。`time_precision = "day"` 表示来源只有 UTC 日期精度。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct TimelineEventView {
    pub id: String,
    /// `audit` / `instance` / `push` / `availability` / `webhook`
    pub source: String,
    pub event_type: String,
    pub occurred_at: String,
    pub time_precision: String,
    pub actor: Option<String>,
    pub service_id: Option<String>,
    pub service_name: Option<String>,
    pub resource_type: Option<String>,
    pub resource_key: Option<String>,
    pub version: Option<i64>,
    pub status: Option<String>,
    #[ts(type = "Record<string, unknown>")]
    pub details: serde_json::Value,
}

/// 注册表里的一个存活实例。
///
/// 字段来自 Redis 注册快照——**没有注册时间与心跳时间**：快照只回答「此刻谁还活着」，
/// 上次心跳要额外存，而注册表靠 TTL 过期，不维护这个值。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct InstanceSummary {
    /// 这一轮运行的实例 ID（服务端每次注册生成，UUIDv7）
    pub instance_id: String,
    /// 稳定身份的 **hash**：历史事件等接口的查询键
    pub instance_key: String,
    /// 客户端源地址（最近一次注册的来源）
    pub client_addr: String,
    /// `active`（在线）/ `offline`（已下线）
    pub status: String,
    /// 下线原因：`heartbeat_timeout` / `graceful_shutdown` / `namespace_deleted`；在线时为空
    pub offline_reason: Option<String>,
    /// 这个稳定身份累计重启次数（同一 instance_key 重复注册累加）
    pub restart_count: i32,
    /// 首次注册时间（RFC3339）
    pub registered_at: String,
    /// 最近一次心跳时间（RFC3339）
    pub last_seen_at: String,
    /// 下线时间（RFC3339）；在线时为空
    pub offline_at: Option<String>,
    /// 所属服务名
    pub service: String,
    /// `host:port`
    pub endpoint: String,
    pub host: String,
    pub port: u16,
    pub weight: u32,
    pub tags: Vec<String>,
    /// HTTP 健康检查地址；未配置为空
    pub health_check_url: Option<String>,
    /// 最近一次推送回执；还没收过任何响应为 `null`
    pub last_push: Option<InstancePushView>,
}

/// 某个实例最近一次推送回执。
///
/// 来自控制面内存（协议 feedback 带 `node.id`，但 `push_results` 是按版本聚合的，
/// 拆不到实例），所以进程重启后这里会变回 `null`，直到该实例再收一次。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct InstancePushView {
    /// 客户端确认的版本（空间级微秒时间戳）
    pub version: i64,
    /// `true` = 收下（ACK），`false` = 拒收（NACK）
    pub acked: bool,
    /// 距离最近一次回执过了多少秒
    pub at_secs: u64,
}

/// `GET /api/v1/namespaces/{ns}/instances`：该空间当前存活的实例。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct InstanceListResponse {
    pub instances: Vec<InstanceSummary>,
}

/// 一天的可用性。`day` 是 UTC 日期。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AvailabilityDayView {
    /// `YYYY-MM-DD`（UTC）
    pub day: String,
    /// 这一天实例在线的秒数（多实例同时在线时每秒计多次，可能超过 86400）；
    /// `0` = 那天没有任何实例在线，不是「全天可用」
    pub checked_sec: i64,
    /// 其中健康的秒数
    pub healthy_sec: i64,
    /// 当天峰值实例数（`0` = 没有采样到）
    pub peak_instances: i64,
    /// `up` / `degraded` / `down` / `unknown`
    pub state: String,
}

/// `GET /api/v1/namespaces/{ns}/instances/{key}/availability`：一个实例（跨重启）的在线与健康时长。
///
/// 按 `instanceKey` 聚合、`instanceId` 分行：同一个 Pod 重启多次时，每次运行是独立一行。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct InstanceAvailabilityResponse {
    pub instance_key: String,
    /// 按运行分组，新的在前
    pub runs: Vec<InstanceRunView>,
}

/// 一次运行（一次注册）的可用性。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct InstanceRunView {
    /// 这次运行的身份（每次注册重新分配）
    pub instance_id: String,
    /// 最近一次有记录的日期，`YYYY-MM-DD`
    pub last_day: String,
    /// 累计在线秒数
    pub checked_sec: i64,
    /// 累计健康秒数
    pub healthy_sec: i64,
    /// 这段时间的可用率（0~1）
    pub uptime: Option<f64>,
    /// 按天，**只含有记录的天**，日期升序
    pub days: Vec<AvailabilityDayView>,
}

/// 一个服务在窗口内的可用性。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AvailabilityView {
    pub service_id: String,
    /// 窗口可用率（0~1）= 健康秒数 / 在线秒数。没有观测时为 `null` —— 前端显示 `—`，不是 `0%`
    pub uptime: Option<f64>,
    /// 窗口档位：`up` / `degraded` / `down` / `unknown`
    pub grade: String,
    pub checked_sec: i64,
    /// 其中健康的秒数
    pub healthy_sec: i64,
    /// 窗口内单日峰值实例数的最大值；`0` = 没有采样到
    pub peak_instances: i64,
    /// 按天，**只含有记录的天**：没数据的那天由前端画灰，不在后端补空行
    pub days: Vec<AvailabilityDayView>,
}

/// `GET /api/v1/namespaces/{ns}/availability`：当前页服务在窗口内的可用性。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct AvailabilityListResponse {
    pub services: Vec<AvailabilityView>,
}

/// `GET /api/v1/namespaces/{ns}/push-results`：推送回执汇总。
///
/// 按 `(空间, 版本)` 聚合：一次下发可能被多个数据面确认，这里只有计数，没有明细。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PushResultListResponse {
    pub results: Vec<PushResultView>,
}

/// `GET /api/v1/namespaces/{ns}/services/{id}/push-results`：
/// 该服务参与过的类型级响应回执。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ServicePushResultListResponse {
    pub results: Vec<ServicePushResultView>,
}

/// 一个服务在一次类型级 xDS 响应中的参与记录。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ServicePushResultView {
    pub service_id: String,
    /// xDS `version_info`，整份空间快照共用。
    pub version: i64,
    pub type_url: String,
    /// 计数是整份类型级响应的回执，不是该服务独立的 ACK。
    pub ack_count: i64,
    /// NACK 拒绝的是整份响应，不能据此认定该服务有问题。
    pub nack_count: i64,
    pub nack_summary: Vec<NackSummaryView>,
    pub updated_at: String,
}

/// 首页工作台的跨空间运维摘要。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct DashboardSummaryResponse {
    /// 注册表不可用或任一可见空间读取失败时为 `None`。
    pub online_instances: Option<u64>,
    pub service_health: DashboardServiceHealthSummary,
    pub expiring_tokens: Vec<DashboardExpiringTokenView>,
    pub push_failures: Vec<DashboardPushFailureView>,
    pub webhook_failures: Vec<DashboardWebhookFailureView>,
    pub deletion_jobs: Vec<DashboardDeletionJobView>,
}

/// 调用者可读空间内服务的当前健康分档。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct DashboardServiceHealthSummary {
    pub total: u64,
    pub up: u64,
    pub degraded: u64,
    pub down: u64,
    pub unknown: u64,
    pub anomalies: Vec<DashboardServiceHealthView>,
}

/// 需要关注的服务，按严重程度排序。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct DashboardServiceHealthView {
    pub namespace_id: String,
    pub namespace_name: String,
    pub service_id: String,
    pub service_name: String,
    pub state: String,
    pub healthy_instances: u64,
    pub total_instances: u64,
}

/// 调用者可见、即将过期的数据面令牌。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct DashboardExpiringTokenView {
    pub token_id: String,
    pub namespace_id: String,
    pub namespace_name: String,
    pub name: String,
    pub expires_at: String,
}

/// 调用者可读空间内的近期 NACK 汇总。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct DashboardPushFailureView {
    pub namespace_id: String,
    pub namespace_name: String,
    pub version: i64,
    /// 该版本的累计次数；详情是最新一次 NACK 摘要。
    pub nack_count: i64,
    pub updated_at: String,
}

/// 系统级 Webhook 管理员可见的终态投递失败。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct DashboardWebhookFailureView {
    pub delivery_id: String,
    pub webhook_id: String,
    pub webhook_name: String,
    pub event: String,
    pub attempts: u32,
    pub http_code: Option<i32>,
    pub created_at: String,
}

/// 调用者可见的近期进行中或降级删除作业。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct DashboardDeletionJobView {
    pub job_id: String,
    pub namespace_id: String,
    pub namespace_name: String,
    pub phase: String,
    pub started_at: String,
    pub updated_at: String,
}

/// 一个版本的推送结果。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct PushResultView {
    /// 协议里的 `version_info`：空间级微秒时间戳
    pub version: i64,
    /// 确认收到的次数
    pub ack_count: i64,
    /// 被拒绝的**累计**次数。与最近一次的摘要无关
    pub nack_count: i64,
    /// 最近一次窗口里 NACK 的原因摘要（已去重）
    pub nack_summary: Vec<NackSummaryView>,
    /// 最后一次写入时间（UTC，RFC3339）
    pub updated_at: String,
}

/// 一条 NACK 原因及其在该窗口内出现的次数。
///
/// 实现 `Deserialize`：库里的 `nack_summary` 是 JSON 文本，路由层要把它解析成
/// 结构化再吐给前端。
#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct NackSummaryView {
    pub message: String,
    pub count: i64,
}

/// `GET /api/v1/namespaces/{ns}/instances/{key}/events`：一个实例的生命周期事件。
///
/// 按 `instanceKey` 查而不是实例 id：后者每次重启都换，用它只能看到一轮。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct InstanceEventListResponse {
    pub instance_key: String,
    pub events: Vec<InstanceEventView>,
}

/// 一条生命周期事件。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct InstanceEventView {
    pub id: String,
    pub service_id: String,
    /// 这一轮注册的实例 id（重启就换）
    pub runtime_id: Option<String>,
    /// `registered` / `restarted` / `recovered` / `heartbeat_lost` / `deregistered`
    pub event_type: String,
    /// 事件细节，各类型字段不同，原样透出
    #[ts(type = "Record<string, unknown>")]
    pub detail: serde_json::Value,
    /// UTC，RFC3339
    pub created_at: String,
}

/// 服务视图：注册快照里的一个服务。策略拿它当目标，`tags` 参与目标匹配。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ServiceView {
    pub id: String,
    pub namespace_id: String,
    /// 服务名：同一空间内唯一
    pub name: String,
    /// 标签：`{ key: value }`，策略的 `match.tags` 按它选目标
    #[ts(type = "Record<string, string>")]
    pub tags: serde_json::Value,
    pub description: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// `GET /api/v1/namespaces/{ns}/services`：空间内的服务清单。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ServiceListResponse {
    pub services: Vec<ServiceView>,
}

/// `PUT /api/v1/namespaces/{ns}/services/{id}`：改标签或描述。
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UpdateServiceRequest {
    /// 不传 = 不改标签
    #[serde(default)]
    #[ts(type = "Record<string, string> | null")]
    pub tags: Option<serde_json::Value>,
    /// 不传 = 不改描述
    #[serde(default)]
    pub description: Option<String>,
}

/// 密文视图：**只有元数据**。值以密文形态落库，写入后任何接口都不回明文。
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SecretView {
    pub id: String,
    pub namespace_id: String,
    /// 管理标识，空间内唯一。配置内容里用 `${{ secrets.<key> }}` 引用
    pub key: String,
    /// 内容修订号，编辑时带回做乐观锁
    pub rev: i64,
    /// 当前密文所用密钥的版本标识
    pub key_id: String,
    pub created_at: String,
    pub updated_at: String,
}

/// `GET /api/v1/namespaces/{ns}/secrets`
#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SecretListResponse {
    pub secrets: Vec<SecretView>,
}

/// `POST /api/v1/namespaces/{ns}/secrets`
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct CreateSecretRequest {
    pub key: String,
    /// 明文值；上限 64KB。落库前加密，任何接口不再返回
    pub value: String,
}

/// `PUT /api/v1/namespaces/{ns}/secrets/{id}`：整体替换值，用当前钥重新加密。
#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct UpdateSecretRequest {
    /// 新 key：允许改名。引用写成 `${{ secrets.<key> }}`，改名后旧引用按缺失处理
    pub key: String,
    /// 新值。`null` / 缺省表示**只改名、不动值**——值封存后前端拿不到明文，
    /// 强制重填等于要求用户一直留着原文
    #[serde(default)]
    pub value: Option<String>,
    /// 客户端读到的 `rev`；不一致返回 409
    pub rev: i64,
}
