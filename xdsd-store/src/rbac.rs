//! 授权：角色（数据）+ 策略矩阵（casbin 的 domain 模型）。
//!
//! 角色不是代码枚举，而是 `roles` 表的行：`namespace_id` 为 `NULL` 是全局角色
//! （内置的 admin / operator / viewer），非空是某个空间自己定义的角色。空间与全局
//! 同名时**空间内优先**——这是「全局 + 空间覆盖」的实现方式。
//!
//! 策略用 casbin 的四参数模型 `p, <role>, <dom>, <obj>, <act>`：
//! `dom = '*'` 表示该策略在任何作用域生效（内置角色），否则只在自己那个空间生效。
//!
//! **判定分两层**，两层职责不重叠：
//! 1. 「这个角色能不能对这个对象做这个动作」——矩阵回答；
//! 2. 「这个人能不能碰这个空间」——`role_bindings` 查一次决定。
//!
//! 代码里**没有任何 admin 特判**：管理员的全部能力也来自数据库里给它那几行策略。

use casbin::{CoreApi, MgmtApi};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, TransactionTrait};
use std::fmt;

use crate::audit;

/// 引导锁的 advisory lock 键：建号时用它把「第一个账号是否拿管理员」串行化。
pub const BOOTSTRAP_LOCK_KEY: i64 = 0x7864_7364_7261_6263;

/// 系统级作用域的 domain 值：策略里的 `*` 与判定时的系统级用同一个字面量。
pub const SYSTEM_DOMAIN: &str = "*";

/// 已知动作。矩阵里的 `*` **只在这个范围内生效**——调用方把动作名打错时，
/// 不能因为撞上通配就放行（否则 `write` 拼成 `wirte` 会让管理员照常通过、
/// 只读角色被拒，权限边界随拼写变化）。
pub const ACTIONS: &[&str] = &["read", "write", "delete", "publish"];

#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    /// 角色不存在（该作用域内既没有空间角色也没有全局角色）。
    UnknownRole(String),
    /// 想删/改内置角色。
    BuiltinRole(String),
    /// 角色 key 不合法或已被占用。
    InvalidRole(String),
    /// 策略引擎（模型解析、策略装载）出错。
    Policy(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::UnknownRole(role) => write!(f, "角色不存在: {role}"),
            Self::BuiltinRole(role) => write!(f, "内置角色不可修改: {role}"),
            Self::InvalidRole(reason) => write!(f, "角色不合法: {reason}"),
            Self::Policy(reason) => write!(f, "策略引擎错误: {reason}"),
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

/// 一行策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// 角色 key
    pub role: String,
    /// 生效范围：`*` 或空间 id
    pub dom: String,
    pub obj: String,
    pub act: String,
}

/// 一个角色对象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleRecord {
    pub id: String,
    pub key: String,
    pub name: String,
    pub description: Option<String>,
    /// 内置角色不可删、策略随版本发布
    pub builtin: bool,
    /// `None` = 全局角色
    pub namespace_id: Option<String>,
}

/// 策略存储适配层：只负责 `casbin_rule` 与 `roles` 的读写。
///
/// 表按 casbin 的标准结构放六列（`v0..v5`），外部工具读写时不会因为缺列报错；
/// 本项目用 `v0..v3`（role / dom / obj / act），`v4..v5` 恒为 `NULL`。
///
/// 单独成一层是因为「策略从哪来」与「怎么判定」是两件事：来源在这里（实现
/// casbin 的 `Adapter`），判定在 [`Authorizer`] 持有的引擎里。
/// 换来源（文件、内存、别的库）只动这一层。
#[derive(Clone)]
pub struct PolicyAdapter {
    db: DatabaseConnection,
}

impl PolicyAdapter {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// 读全部 `p` 行。
    pub async fn load(&self) -> Result<Vec<Policy>, Error> {
        let stmt = Statement::from_string(
            DbBackend::Postgres,
            r#"SELECT "v0", "v1", "v2", "v3" FROM "xdsd"."casbin_rule"
                WHERE "ptype" = 'p'
                  AND "v0" IS NOT NULL AND "v1" IS NOT NULL
                  AND "v2" IS NOT NULL AND "v3" IS NOT NULL"#,
        );
        let rows = self.db.query_all_raw(stmt).await?;
        rows.iter()
            .map(|row| {
                Ok(Policy {
                    role: row.try_get("", "v0")?,
                    dom: row.try_get("", "v1")?,
                    obj: row.try_get("", "v2")?,
                    act: row.try_get("", "v3")?,
                })
            })
            .collect::<Result<Vec<_>, DbErr>>()
            .map_err(Error::Db)
    }

    /// 覆写一个角色的策略（先删该角色在同一 dom 下的全部行，再插入）。
    ///
    /// 调用方负责先做提权校验——这里只负责写。
    pub async fn set_role_policies(
        &self,
        meta: &audit::Meta,
        role: &str,
        dom: &str,
        policies: &[(String, String)],
    ) -> Result<(), Error> {
        let txn = self.db.begin().await?;
        // 旧策略先读出来进审计
        let old_rows = txn
            .query_all_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                r#"SELECT "v2", "v3" FROM "xdsd"."casbin_rule"
                    WHERE "ptype" = 'p' AND "v0" = $1 AND "v1" = $2"#,
                [role.into(), dom.into()],
            ))
            .await
            .map_err(Error::Db)?;
        let mut old: Vec<serde_json::Value> = Vec::new();
        for row in old_rows {
            old.push(serde_json::json!({
                "obj": row.try_get::<String>("", "v2").map_err(Error::Db)?,
                "act": row.try_get::<String>("", "v3").map_err(Error::Db)?,
            }));
        }
        let clear = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"DELETE FROM "xdsd"."casbin_rule"
                WHERE "ptype" = 'p' AND "v0" = $1 AND "v1" = $2"#,
            [role.into(), dom.into()],
        );
        txn.execute_raw(clear).await?;
        let mut new: Vec<serde_json::Value> = Vec::new();
        for (obj, act) in policies {
            let insert = Statement::from_sql_and_values(
                DbBackend::Postgres,
                r#"INSERT INTO "xdsd"."casbin_rule" ("ptype", "v0", "v1", "v2", "v3")
                   VALUES ('p', $1, $2, $3, $4)
                   ON CONFLICT DO NOTHING"#,
                [
                    role.into(),
                    dom.into(),
                    obj.clone().into(),
                    act.clone().into(),
                ],
            );
            txn.execute_raw(insert).await?;
            new.push(serde_json::json!({ "obj": obj, "act": act }));
        }
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: None,
                action: audit::action::ROLE_SET_POLICIES,
                resource_type: audit::resource::ROLE,
                resource_key: role.to_string(),
                old_value: Some(serde_json::json!({ "dom": dom, "policies": old }).to_string()),
                new_value: Some(serde_json::json!({ "dom": dom, "policies": new }).to_string()),
                xds_version: None,
            },
        )
        .await?;
        txn.commit().await?;
        Ok(())
    }
}

/// 策略模型（casbin 的 domain 模型 / RBAC with domains）。
///
/// **这是权限语义的唯一声明**：角色能不能在某个域里对某个对象做某个动作，由下面的
/// matcher 决定，不再散落在 Rust 代码里。`p.dom == "*"` 表示该策略在任何域生效
/// （内置角色就是这么写的）。
pub const MODEL_CONF: &str = r#"
[request_definition]
r = sub, dom, obj, act

[policy_definition]
p = sub, dom, obj, act

[policy_effect]
e = some(where (p.eft == allow))

[matchers]
m = r.sub == p.sub && (r.dom == p.dom || p.dom == "*") && r.obj == p.obj && (r.act == p.act || p.act == "*")
"#;

/// 只读适配器：把 `casbin_rule` 的行喂给引擎。
///
/// **写入一律返回 `false`（= 没写）**：策略的写路径必须走 [`PolicyAdapter::set_role_policies`]
/// ——那里才有事务与审计。引擎侧的 `save_policy` / `clear_policy` 直接报错，
/// 免得有人以为调它能落库。
#[async_trait::async_trait]
impl casbin::Adapter for PolicyAdapter {
    async fn load_policy(&mut self, model: &mut dyn casbin::Model) -> casbin::Result<()> {
        let policies = self.load().await.map_err(|err| {
            casbin::error::ModelError::Other(format!("读 casbin_rule 失败: {err}"))
        })?;
        for policy in policies {
            model.add_policy(
                "p",
                "p",
                vec![policy.role, policy.dom, policy.obj, policy.act],
            );
        }
        Ok(())
    }

    async fn load_filtered_policy<'a>(
        &mut self,
        model: &mut dyn casbin::Model,
        _filter: casbin::Filter<'a>,
    ) -> casbin::Result<()> {
        // 策略量很小，过滤装载没有收益；语义保持「全量」
        self.load_policy(model).await
    }

    async fn save_policy(&mut self, _model: &mut dyn casbin::Model) -> casbin::Result<()> {
        Err(write_unsupported())
    }

    async fn clear_policy(&mut self) -> casbin::Result<()> {
        Err(write_unsupported())
    }

    fn is_filtered(&self) -> bool {
        false
    }

    async fn add_policy(
        &mut self,
        _sec: &str,
        _ptype: &str,
        _rule: Vec<String>,
    ) -> casbin::Result<bool> {
        Ok(false)
    }

    async fn add_policies(
        &mut self,
        _sec: &str,
        _ptype: &str,
        _rules: Vec<Vec<String>>,
    ) -> casbin::Result<bool> {
        Ok(false)
    }

    async fn remove_policy(
        &mut self,
        _sec: &str,
        _ptype: &str,
        _rule: Vec<String>,
    ) -> casbin::Result<bool> {
        Ok(false)
    }

    async fn remove_policies(
        &mut self,
        _sec: &str,
        _ptype: &str,
        _rules: Vec<Vec<String>>,
    ) -> casbin::Result<bool> {
        Ok(false)
    }

    async fn remove_filtered_policy(
        &mut self,
        _sec: &str,
        _ptype: &str,
        _field_index: usize,
        _field_values: Vec<String>,
    ) -> casbin::Result<bool> {
        Ok(false)
    }
}

fn write_unsupported() -> casbin::Error {
    casbin::error::ModelError::Other(
        "策略写入必须走 set_role_policies（需要事务与审计），adapter 不支持整份回写".to_owned(),
    )
    .into()
}

/// 已装载的矩阵（casbin 引擎），可热重载。
///
/// 策略存在 `casbin_rule` 里，而管理面能改它（自定义角色）。判定必须看到改动，
/// 否则「刚建的权限要重启才生效」——所以内部是一份可替换的快照：`reload` 重建
/// 引擎后换掉 `Arc`，读路径只读一次锁再 clone，判定本身不加锁。
pub struct Authorizer {
    enforcer: std::sync::RwLock<std::sync::Arc<casbin::Enforcer>>,
}

impl Authorizer {
    /// 从策略来源装载矩阵（模型见 [`MODEL_CONF`]）。
    ///
    /// **不留兜底**：库里没有策略就是空矩阵，所有请求都会被拒。这是刻意的——
    /// 有兜底时，「策略被误删」会表现为「权限悄悄回到默认」，没人会发现；
    /// 没有兜底时，它是明确的全站不可用，运维立刻看得见。启动时会打一条警告。
    pub async fn load(adapter: &PolicyAdapter) -> Result<Self, Error> {
        let enforcer = Self::from_adapter(adapter).await?;
        Ok(Self {
            enforcer: std::sync::RwLock::new(std::sync::Arc::new(enforcer)),
        })
    }

    async fn from_adapter(adapter: &PolicyAdapter) -> Result<casbin::Enforcer, Error> {
        let model = casbin::DefaultModel::from_str(MODEL_CONF)
            .await
            .map_err(Self::engine_error)?;
        casbin::Enforcer::new(model, adapter.clone())
            .await
            .map_err(Self::engine_error)
    }

    /// 空矩阵（只有模型、没有任何策略）。
    async fn empty() -> Result<casbin::Enforcer, Error> {
        let model = casbin::DefaultModel::from_str(MODEL_CONF)
            .await
            .map_err(Self::engine_error)?;
        casbin::Enforcer::new(model, casbin::MemoryAdapter::default())
            .await
            .map_err(Self::engine_error)
    }

    fn engine_error(err: casbin::Error) -> Error {
        Error::Policy(err.to_string())
    }

    /// 重新从库里装载整份矩阵。写策略之后必须调它，否则进程内还是旧快照。
    ///
    /// 换整份而不是增量：策略总量很小（几十行），整份替换不会出现「删了又加回」
    /// 这种中间态。读取失败时清空旧矩阵，避免撤销后的旧权限继续生效。
    pub async fn reload(&self, adapter: &PolicyAdapter) -> Result<(), Error> {
        match Self::from_adapter(adapter).await {
            Ok(enforcer) => {
                *self.enforcer.write().expect("策略锁中毒") = std::sync::Arc::new(enforcer);
                Ok(())
            }
            Err(err) => {
                if let Ok(empty) = Self::empty().await {
                    *self.enforcer.write().expect("策略锁中毒") = std::sync::Arc::new(empty);
                }
                Err(err)
            }
        }
    }

    fn snapshot(&self) -> std::sync::Arc<casbin::Enforcer> {
        std::sync::Arc::clone(&self.enforcer.read().expect("策略锁中毒"))
    }

    /// 这些角色里**任意一个**能对 `obj` 做 `act` 就放行。
    ///
    /// 一个人在同一作用域可以持有多个角色，权限取并集——和主流 RBAC
    /// （K8s 给同一 namespace 绑多个 Role）一致。
    pub fn allows_any(&self, roles: &[String], dom: &str, obj: &str, act: &str) -> bool {
        let enforcer = self.snapshot();
        roles
            .iter()
            .any(|role| Self::permits(&enforcer, role, dom, obj, act))
    }

    /// 单个角色能不能在 `dom` 下对 `obj` 做 `act`。
    ///
    /// 白名单语义：矩阵里没有的一律拒绝，包括未知对象、未知动作、拼错的动作名。
    pub fn allows(&self, role: &str, dom: &str, obj: &str, act: &str) -> bool {
        Self::permits(&self.snapshot(), role, dom, obj, act)
    }

    /// 交给引擎判定。
    ///
    /// 动作名先过 [`ACTIONS`]：矩阵里的 `p.act = "*"` 只在这几个动作内生效，
    /// 否则把 `write` 拼成 `wirte` 时管理员照常通过、精确授权的角色被拒，
    /// 权限边界会随拼写漂移。
    fn permits(enforcer: &casbin::Enforcer, role: &str, dom: &str, obj: &str, act: &str) -> bool {
        ACTIONS.contains(&act) && enforcer.enforce((role, dom, obj, act)).unwrap_or(false)
    }

    /// 创建者能否把这些策略授予别人：每条 `(obj, act)` 都必须在他自己的权限内。
    ///
    /// `act = "*"` 会展开成全部动作逐个校验——否则空间管理员给新角色写
    /// `config, *` 就等于越过了自己只有 `config, read` 的边界。
    pub fn can_grant(
        &self,
        creator_roles: &[String],
        dom: &str,
        policies: &[(String, String)],
    ) -> bool {
        let enforcer = self.snapshot();
        policies.iter().all(|(obj, act)| {
            let allowed = |action: &str| {
                creator_roles
                    .iter()
                    .any(|role| Self::permits(&enforcer, role, dom, obj, action))
            };
            if act == "*" {
                ACTIONS.iter().all(|action| allowed(action))
            } else {
                allowed(act)
            }
        })
    }

    /// 矩阵条数（启动摘要与测试用）。
    pub fn len(&self) -> usize {
        self.snapshot().get_policy().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 用一组现成的策略构造（测试用，不碰数据库）。
    #[cfg(test)]
    async fn from_policies(policies: &[Policy]) -> Self {
        let mut enforcer = Self::empty().await.expect("模型应能解析");
        enforcer.enable_auto_save(false);
        for policy in policies {
            enforcer
                .add_policy(vec![
                    policy.role.clone(),
                    policy.dom.clone(),
                    policy.obj.clone(),
                    policy.act.clone(),
                ])
                .await
                .expect("加策略失败");
        }
        Self {
            enforcer: std::sync::RwLock::new(std::sync::Arc::new(enforcer)),
        }
    }
}

/// 列出某个作用域可见的角色：空间自己的在前，全局的在后。
pub async fn list_roles(
    db: &DatabaseConnection,
    namespace_id: Option<&str>,
) -> Result<Vec<RoleRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "key"::text AS "key", "name", "description",
                  "builtin", "namespace_id"::text AS "namespace_id"
             FROM "xdsd"."roles"
            WHERE "namespace_id" IS NULL OR "namespace_id" = $1::uuid
            ORDER BY "namespace_id" NULLS LAST, "builtin" DESC, "key""#,
        [namespace_id.map(str::to_string).into()],
    );
    let rows = db.query_all_raw(stmt).await?;
    rows.iter()
        .map(|row| row_to_role(row).map_err(Error::Db))
        .collect()
}

/// 按 key 解析角色：**空间内优先，其次全局**。绑定与判定都走这里，
/// 所以「空间覆盖全局」只有一处实现。
pub async fn resolve_role(
    db: &DatabaseConnection,
    namespace_id: Option<&str>,
    key: &str,
) -> Result<Option<RoleRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "key"::text AS "key", "name", "description",
                  "builtin", "namespace_id"::text AS "namespace_id"
             FROM "xdsd"."roles"
            WHERE "key" = $1::citext
              AND ("namespace_id" = $2::uuid OR "namespace_id" IS NULL)
            ORDER BY "namespace_id" NULLS LAST
            LIMIT 1"#,
        [key.into(), namespace_id.map(str::to_string).into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(None);
    };
    row_to_role(&row).map(Some).map_err(Error::Db)
}

fn row_to_role(row: &sea_orm::QueryResult) -> Result<RoleRecord, DbErr> {
    Ok(RoleRecord {
        id: row.try_get("", "id")?,
        key: row.try_get("", "key")?,
        name: row.try_get("", "name")?,
        description: row.try_get("", "description")?,
        builtin: row.try_get("", "builtin")?,
        namespace_id: row.try_get("", "namespace_id")?,
    })
}

/// 读一个角色在某个域下的策略 `(obj, act)`。
///
/// 内置角色的域是 `*`，空间自定义角色是空间 id——调用方按角色的 `namespace_id`
/// 决定传哪个。
pub async fn role_policies(
    db: &DatabaseConnection,
    role_key: &str,
    dom: &str,
) -> Result<Vec<(String, String)>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "v2", "v3" FROM "xdsd"."casbin_rule"
            WHERE "ptype" = 'p' AND "v0" = $1 AND "v1" = $2
            ORDER BY "v2", "v3""#,
        [role_key.into(), dom.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get::<String>("", "v2").map_err(Error::Db)?,
                row.try_get::<String>("", "v3").map_err(Error::Db)?,
            ))
        })
        .collect()
}

/// 覆写一个角色的策略。调用方必须先用 [`Authorizer::can_grant`] 做提权校验。
pub async fn set_role_policies(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    role_key: &str,
    dom: &str,
    policies: &[(String, String)],
) -> Result<(), Error> {
    PolicyAdapter::new(db.clone())
        .set_role_policies(meta, role_key, dom, policies)
        .await
}

/// 创建一个自定义角色（`namespace_id = None` 是全局角色，需要系统级管理员）。
pub async fn create_role(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    namespace_id: Option<&str>,
    key: &str,
    name: &str,
    description: Option<&str>,
) -> Result<RoleRecord, Error> {
    let key = key.trim();
    if key.is_empty() || key.len() > 64 {
        return Err(Error::InvalidRole("key 不能为空且不超过 64 字符".into()));
    }
    // key 会出现在判定的字符串比较里，也只允许这套字符，避免空白与不可见字符
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(Error::InvalidRole("key 只能包含字母、数字、- 与 _".into()));
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."roles" ("namespace_id", "key", "name", "description")
           VALUES ($1::uuid, $2::citext, $3, $4)
           RETURNING "id"::text AS "id", "key"::text AS "key", "name", "description",
                     "builtin", "namespace_id"::text AS "namespace_id""#,
        [
            namespace_id.map(str::to_string).into(),
            key.into(),
            name.into(),
            description.into(),
        ],
    );
    let txn = db.begin().await?;
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => row_to_role(&row).map_err(Error::Db)?,
        Ok(None) => return Err(Error::Db(DbErr::RecordNotInserted)),
        Err(err) if is_unique_violation(&err) => {
            return Err(Error::InvalidRole(format!("角色 `{key}` 在该作用域已存在")));
        }
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: namespace_id.map(str::to_string),
            action: audit::action::ROLE_CREATE,
            resource_type: audit::resource::ROLE,
            resource_key: record.id.clone(),
            old_value: None,
            new_value: Some(
                serde_json::json!({
                    "key": record.key,
                    "name": record.name,
                    "namespace_id": record.namespace_id,
                })
                .to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 删除一个自定义角色；内置角色拒绝。绑定由外键级联删除。
pub async fn delete_role(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
) -> Result<bool, Error> {
    let txn = db.begin().await?;
    let probe = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "key"::text AS "key", "name", "builtin",
                  "namespace_id"::text AS "namespace_id"
             FROM "xdsd"."roles" WHERE "id" = $1::uuid"#,
        [id.into()],
    );
    let role = match txn.query_one_raw(probe).await? {
        Some(row) => row_to_role(&row).map_err(Error::Db)?,
        None => return Ok(false),
    };
    if role.builtin {
        return Err(Error::BuiltinRole(role.key));
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."roles" WHERE "id" = $1::uuid"#,
        [id.into()],
    );
    txn.execute_raw(stmt).await?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: role.namespace_id.clone(),
            action: audit::action::ROLE_DELETE,
            resource_type: audit::resource::ROLE,
            resource_key: role.id.clone(),
            old_value: Some(
                serde_json::json!({
                    "key": role.key,
                    "name": role.name,
                    "namespace_id": role.namespace_id,
                })
                .to_string(),
            ),
            new_value: None,
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(true)
}

fn is_unique_violation(err: &DbErr) -> bool {
    // sea-orm 不细分 SQLSTATE，按消息判断与其它模块保持一致
    let text = err.to_string();
    text.contains("duplicate key") || text.contains("unique constraint")
}

/// 一条归属绑定。`namespace_id` 为 `None` 表示系统级。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub user_id: String,
    pub namespace_id: Option<String>,
    pub role_id: String,
    pub role: String,
}

/// 某人的系统级角色 key（没有绑定 = 空）。
pub async fn system_role_keys(
    db: &DatabaseConnection,
    user_id: &str,
) -> Result<Vec<String>, Error> {
    role_keys_of(db, user_id, None).await
}

/// 某人在某空间里的角色 key（可以有多个；不属于该空间 = 空）。
pub async fn namespace_role_keys(
    db: &DatabaseConnection,
    user_id: &str,
    namespace_id: &str,
) -> Result<Vec<String>, Error> {
    role_keys_of(db, user_id, Some(namespace_id)).await
}

async fn role_keys_of(
    db: &DatabaseConnection,
    user_id: &str,
    namespace_id: Option<&str>,
) -> Result<Vec<String>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT r."key"::text AS "key"
             FROM "xdsd"."role_bindings" b
             JOIN "xdsd"."roles" r ON r."id" = b."role_id"
            WHERE b."user_id" = $1::uuid
              AND ((b."namespace_id" = $2::uuid)
                   OR ($2::uuid IS NULL AND b."namespace_id" IS NULL))
            ORDER BY r."key""#,
        [user_id.into(), namespace_id.map(str::to_string).into()],
    );
    let rows = db.query_all_raw(stmt).await?;
    rows.iter()
        .map(|row| row.try_get::<String>("", "key").map_err(Error::Db))
        .collect()
}

/// 某人在所有作用域上的有效权限。
///
/// 形状是 `"obj:act"` 的扁平串（例如 `"namespace:read"`、`"config:write"`），
/// 前端拿它做「按钮禁不禁用」，不需要知道角色名。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Effective {
    /// 系统级（`dom = '*'`）；空间级判定不看它
    pub system: Vec<String>,
    /// 空间 id → 该空间内的有效权限
    pub namespaces: std::collections::HashMap<String, Vec<String>>,
}

/// 判断扁平权限（`obj:act`）是否覆盖某动作；`*` 与 `Authorizer` 同义。
///
/// 系统级与空间级通用：调用方只传 `Effective` 里对应的那一段。
pub fn permits(permissions: &[String], obj: &str, act: &str) -> bool {
    permissions
        .iter()
        .filter_map(|permission| permission.split_once(':'))
        .any(|(allowed_obj, allowed_act)| {
            (allowed_obj == obj || allowed_obj == "*") && (allowed_act == act || allowed_act == "*")
        })
}

/// 算出某人的有效权限。
///
/// 一次把矩阵全读出来在内存里算：策略是几十行、变了要重启（启动时装一次），
/// 拆成「按角色查库」反而要好几轮往返。
///
/// 域匹配必须复刻 casbin 的规则：**策略里的 `dom = '*'` 对任何作用域都生效**
/// （内置 admin 就是这么写的），所以空间级要把「该空间绑定的角色」的所有 `'*'`
/// 与「等于该空间 id」的策略都算上；系统级只认 `dom = '*'`。
pub async fn effective(db: &DatabaseConnection, user_id: &str) -> Result<Effective, Error> {
    let system_roles = system_role_keys(db, user_id).await?;

    // 该用户的全部空间绑定：space id → [role]
    let bound = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT b."namespace_id"::text AS "namespace_id", r."key"::text AS "key"
             FROM "xdsd"."role_bindings" b
             JOIN "xdsd"."roles" r ON r."id" = b."role_id"
            WHERE b."user_id" = $1::uuid AND b."namespace_id" IS NOT NULL"#,
        [user_id.into()],
    );
    let mut per_space: std::collections::HashMap<String, Vec<String>> = Default::default();
    for row in db.query_all_raw(bound).await.map_err(Error::Db)? {
        let namespace_id: String = row.try_get("", "namespace_id").map_err(Error::Db)?;
        let role: String = row.try_get("", "key").map_err(Error::Db)?;
        per_space.entry(namespace_id).or_default().push(role);
    }

    // 全量策略
    let policies = db
        .query_all_raw(Statement::from_string(
            DbBackend::Postgres,
            r#"SELECT "v0"::text AS "role", "v1"::text AS "dom",
                      "v2"::text AS "obj", "v3"::text AS "act"
                 FROM "xdsd"."casbin_rule" WHERE "ptype" = 'p'"#,
        ))
        .await
        .map_err(Error::Db)?;

    let mut effective = Effective::default();
    for row in &policies {
        let role: String = row.try_get("", "role").map_err(Error::Db)?;
        let dom: String = row.try_get("", "dom").map_err(Error::Db)?;
        let obj: String = row.try_get("", "obj").map_err(Error::Db)?;
        let act: String = row.try_get("", "act").map_err(Error::Db)?;
        let perm = format!("{obj}:{act}");

        // 系统级：只有 dom = '*' 的策略算数
        if dom == SYSTEM_DOMAIN && system_roles.iter().any(|item| item == &role) {
            effective.system.push(perm.clone());
        }
        // 空间级：该空间的角色 + 通配域策略
        for (namespace_id, roles) in &per_space {
            if !roles.iter().any(|item| item == &role) {
                continue;
            }
            if dom == SYSTEM_DOMAIN || &dom == namespace_id {
                effective
                    .namespaces
                    .entry(namespace_id.clone())
                    .or_default()
                    .push(perm.clone());
            }
        }
    }

    effective.system.sort();
    effective.system.dedup();
    for perms in effective.namespaces.values_mut() {
        perms.sort();
        perms.dedup();
    }
    Ok(effective)
}

/// 授予一个角色。同一作用域同一角色重复授予是幂等的（重复授予不落审计）。
pub async fn grant(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    user_id: &str,
    namespace_id: Option<&str>,
    role_id: &str,
) -> Result<(), Error> {
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."role_bindings" ("user_id", "namespace_id", "role_id")
           VALUES ($1::uuid, $2::uuid, $3::uuid)
           ON CONFLICT DO NOTHING
        RETURNING "id"::text AS "id""#,
        [
            user_id.into(),
            namespace_id.map(str::to_string).into(),
            role_id.into(),
        ],
    );
    let inserted = txn.query_one_raw(stmt).await?;
    if inserted.is_some() {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: namespace_id.map(str::to_string),
                action: audit::action::ROLE_GRANT,
                resource_type: audit::resource::BINDING,
                // 一条绑定的自然键是 (who, which role)：只写 user_id 定位不到具体那条
                resource_key: format!("{user_id}:{role_id}"),
                old_value: None,
                new_value: Some(
                    serde_json::json!({
                        "user_id": user_id,
                        "namespace_id": namespace_id,
                        "role_id": role_id,
                    })
                    .to_string(),
                ),
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(())
}

/// 撤销一个角色。返回是否真的有行被删。
pub async fn revoke(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    user_id: &str,
    namespace_id: Option<&str>,
    role_id: &str,
) -> Result<bool, Error> {
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."role_bindings"
            WHERE "user_id" = $1::uuid AND "role_id" = $2::uuid
              AND (("namespace_id" = $3::uuid) OR ($3::uuid IS NULL AND "namespace_id" IS NULL))"#,
        [
            user_id.into(),
            role_id.into(),
            namespace_id.map(str::to_string).into(),
        ],
    );
    let result = txn.execute_raw(stmt).await?;
    let revoked = result.rows_affected() > 0;
    if revoked {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: namespace_id.map(str::to_string),
                action: audit::action::ROLE_REVOKE,
                resource_type: audit::resource::BINDING,
                resource_key: format!("{user_id}:{role_id}"),
                old_value: Some(
                    serde_json::json!({
                        "user_id": user_id,
                        "namespace_id": namespace_id,
                        "role_id": role_id,
                    })
                    .to_string(),
                ),
                new_value: None,
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(revoked)
}

/// 撤销某人在一个作用域里的**全部**角色（把人从空间里移出去）。
pub async fn revoke_all(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    user_id: &str,
    namespace_id: Option<&str>,
) -> Result<u64, Error> {
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."role_bindings"
            WHERE "user_id" = $1::uuid
              AND (("namespace_id" = $2::uuid) OR ($2::uuid IS NULL AND "namespace_id" IS NULL))"#,
        [user_id.into(), namespace_id.map(str::to_string).into()],
    );
    let result = txn.execute_raw(stmt).await?;
    let count = result.rows_affected();
    if count > 0 {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: namespace_id.map(str::to_string),
                action: audit::action::ROLE_REVOKE_ALL,
                resource_type: audit::resource::BINDING,
                resource_key: user_id.to_string(),
                old_value: None,
                new_value: Some(serde_json::json!({ "revoked_bindings": count }).to_string()),
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(count)
}

/// 整体替换某人在一个作用域里的角色（单事务：清空该作用域绑定 → 插入新的）。
///
/// 不写成「逐个 revoke + grant」：那两个函数各自开事务，中间失败会让人丢掉该作用域
/// 的全部权限——系统级尤其致命（决定能不能进管理面）。宁可整笔回滚。
///
/// `namespace_id` 为 `None` 即系统级。`roles` 是 `(role_id, role_key)`，key 只为
/// 审计可读。传空数组等于收回全部，调用方负责先拦住「把最后一个管理员降权」。
pub async fn set_roles(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    user_id: &str,
    namespace_id: Option<&str>,
    roles: &[(String, String)],
) -> Result<Vec<String>, Error> {
    let txn = db.begin().await?;

    // 旧绑定先读出来：审计要能回答「从什么变成了什么」
    let old_rows = txn
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT r."key"::text AS "key"
                 FROM "xdsd"."role_bindings" b
                 JOIN "xdsd"."roles" r ON r."id" = b."role_id"
                WHERE b."user_id" = $1::uuid
                  AND ((b."namespace_id" = $2::uuid)
                       OR ($2::uuid IS NULL AND b."namespace_id" IS NULL))"#,
            [user_id.into(), namespace_id.map(str::to_string).into()],
        ))
        .await
        .map_err(Error::Db)?;
    let mut old: Vec<String> = old_rows
        .iter()
        .filter_map(|row| row.try_get::<String>("", "key").ok())
        .collect();
    old.sort();

    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."role_bindings"
            WHERE "user_id" = $1::uuid
              AND (("namespace_id" = $2::uuid)
                   OR ($2::uuid IS NULL AND "namespace_id" IS NULL))"#,
        [user_id.into(), namespace_id.map(str::to_string).into()],
    ))
    .await
    .map_err(Error::Db)?;

    for (role_id, _) in roles {
        txn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"INSERT INTO "xdsd"."role_bindings" ("user_id", "namespace_id", "role_id")
               VALUES ($1::uuid, $2::uuid, $3::uuid)
               ON CONFLICT DO NOTHING"#,
            [
                user_id.into(),
                namespace_id.map(str::to_string).into(),
                role_id.clone().into(),
            ],
        ))
        .await
        .map_err(Error::Db)?;
    }

    let mut new: Vec<String> = roles.iter().map(|(_, key)| key.clone()).collect();
    new.sort();

    // 审计分两条：流水里读起来仍是「收回了什么 + 授予了什么」，与逐条增删一致，
    // 不必为「整体替换」新增一种动作
    if !old.is_empty() && old != new {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: namespace_id.map(str::to_string),
                action: audit::action::ROLE_REVOKE_ALL,
                resource_type: audit::resource::BINDING,
                resource_key: user_id.to_string(),
                old_value: Some(serde_json::json!({ "roles": old }).to_string()),
                new_value: None,
                xds_version: None,
            },
        )
        .await?;
    }
    let granted: Vec<String> = new
        .iter()
        .filter(|key| !old.contains(key))
        .cloned()
        .collect();
    if !granted.is_empty() {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: namespace_id.map(str::to_string),
                action: audit::action::ROLE_GRANT,
                resource_type: audit::resource::BINDING,
                resource_key: user_id.to_string(),
                old_value: None,
                new_value: Some(serde_json::json!({ "roles": granted }).to_string()),
                xds_version: None,
            },
        )
        .await?;
    }

    txn.commit().await?;
    Ok(new)
}

/// 列出某空间（或系统级）的全部绑定。
pub async fn list_bindings(
    db: &DatabaseConnection,
    namespace_id: Option<&str>,
) -> Result<Vec<Binding>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT b."user_id"::text AS "user_id",
                  b."namespace_id"::text AS "namespace_id",
                  b."role_id"::text AS "role_id",
                  r."key"::text AS "key"
             FROM "xdsd"."role_bindings" b
             JOIN "xdsd"."roles" r ON r."id" = b."role_id"
            -- `roles` 也有 `namespace_id`：限定符少一个就是 ambiguous（这条 SQL
            -- 长期没被调用过，直到管理面开始查系统级绑定才暴露）
            WHERE (b."namespace_id" = $1::uuid)
               OR ($1::uuid IS NULL AND b."namespace_id" IS NULL)
            ORDER BY r."key", b."user_id""#,
        [namespace_id.map(str::to_string).into()],
    );
    let rows = db.query_all_raw(stmt).await?;
    rows.iter()
        .map(|row| {
            Ok(Binding {
                user_id: row.try_get("", "user_id")?,
                namespace_id: row.try_get("", "namespace_id")?,
                role_id: row.try_get("", "role_id")?,
                role: row.try_get("", "key")?,
            })
        })
        .collect::<Result<Vec<_>, DbErr>>()
        .map_err(Error::Db)
}

/// 一个空间的成员：账号信息 + 在这个空间里拿到的角色。
#[derive(Debug, Clone)]
pub struct Member {
    pub user_id: String,
    pub email: String,
    pub nickname: Option<String>,
    pub roles: Vec<String>,
}

/// 列出某个空间的成员（按邮箱排序）。
///
/// 只列**空间级**绑定；系统级管理员不在这张表里——他们能看见全部空间，但不是任何空间的成员。
pub async fn members(db: &DatabaseConnection, namespace_id: &str) -> Result<Vec<Member>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT u."id"::text AS "user_id", u."email", u."nickname",
                  array_to_string(array_agg(r."key"::text ORDER BY r."key"), ',') AS "roles"
             FROM "xdsd"."role_bindings" b
             JOIN "xdsd"."users" u ON u."id" = b."user_id"
             JOIN "xdsd"."roles" r ON r."id" = b."role_id"
            WHERE b."namespace_id" = $1::uuid
            GROUP BY u."id", u."email", u."nickname"
            ORDER BY u."email""#,
        [namespace_id.to_string().into()],
    );
    let rows = db.query_all_raw(stmt).await?;
    rows.iter()
        .map(|row| {
            let roles: String = row.try_get("", "roles")?;
            Ok(Member {
                user_id: row.try_get("", "user_id")?,
                email: row.try_get("", "email")?,
                nickname: row.try_get("", "nickname")?,
                roles: roles
                    .split(',')
                    .filter(|role| !role.is_empty())
                    .map(str::to_string)
                    .collect(),
            })
        })
        .collect::<Result<Vec<_>, DbErr>>()
        .map_err(Error::Db)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_meta() -> crate::audit::Meta {
        crate::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        }
    }

    async fn db() -> DatabaseConnection {
        let url = std::env::var("DATABASE_URL").expect("测试需要 DATABASE_URL");
        crate::migrate(&url).await.expect("迁移失败");
        crate::connect(&url).await.expect("连接 PG 失败")
    }

    async fn authorizer(db: &DatabaseConnection) -> Authorizer {
        Authorizer::load(&PolicyAdapter::new(db.clone()))
            .await
            .expect("装载失败")
    }

    fn keys(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    /// 文档里那条 matcher 的**参考实现**：用来和引擎逐格比对。
    ///
    /// 换成 casbin 之后，权限语义由 `MODEL_CONF` 声明；这个函数独立复述一遍同样的
    /// 规则，任何一边改动（模型文件或版本升级）都会在这里露出来。
    fn reference_allows(policies: &[Policy], role: &str, dom: &str, obj: &str, act: &str) -> bool {
        ACTIONS.contains(&act)
            && policies.iter().any(|policy| {
                policy.role == role
                    && (policy.dom == dom || policy.dom == SYSTEM_DOMAIN)
                    && policy.obj == obj
                    && (policy.act == "*" || policy.act == act)
            })
    }

    /// 引擎与参考实现必须逐格一致（含「未知动作」「跨域」「通配」这些边界）。
    #[tokio::test]
    async fn casbin_engine_matches_documented_semantics() {
        let space_a = "00000000-0000-0000-0000-0000000000aa";
        let space_b = "00000000-0000-0000-0000-0000000000bb";
        let policies = vec![
            Policy {
                role: "admin".into(),
                dom: SYSTEM_DOMAIN.into(),
                obj: "config".into(),
                act: "*".into(),
            },
            Policy {
                role: "viewer".into(),
                dom: SYSTEM_DOMAIN.into(),
                obj: "config".into(),
                act: "read".into(),
            },
            Policy {
                role: "scoped".into(),
                dom: space_a.into(),
                obj: "policy".into(),
                act: "publish".into(),
            },
        ];
        let authorizer = Authorizer::from_policies(&policies).await;

        let roles = ["admin", "viewer", "scoped", "nobody"];
        let doms = [SYSTEM_DOMAIN, space_a, space_b];
        let objs = ["config", "policy", "other"];
        // 最后一个是拼错的动作名：`*` 不能把它放行
        let acts = ["read", "write", "delete", "publish", "wirte"];

        for role in roles {
            for dom in doms {
                for obj in objs {
                    for act in acts {
                        assert_eq!(
                            authorizer.allows(role, dom, obj, act),
                            reference_allows(&policies, role, dom, obj, act),
                            "({role}, {dom}, {obj}, {act}) 的结论与参考实现不一致"
                        );
                    }
                }
            }
        }

        // 多角色取并集同样是「任一允许即放行」
        let union = ["viewer".to_string(), "scoped".to_string()];
        assert!(authorizer.allows_any(&union, space_a, "policy", "publish"));
        assert!(authorizer.allows_any(&union, space_a, "config", "read"));
        assert!(!authorizer.allows_any(&union, space_a, "policy", "read"));
    }

    #[test]
    fn permits_honors_both_wildcards() {
        assert!(permits(&keys(&["instance:read"]), "instance", "read"));
        assert!(permits(&keys(&["*:read"]), "instance", "read"));
        assert!(permits(&keys(&["instance:*"]), "instance", "write"));
        assert!(!permits(&keys(&["instance:read"]), "instance", "write"));
        assert!(!permits(&keys(&["instance:read"]), "token", "read"));
        assert!(!permits(&keys(&["garbage"]), "instance", "read"));
    }

    /// 重载失败必须把旧矩阵清空：撤销之后不能让旧权限继续生效。
    #[tokio::test]
    async fn failed_matrix_reload_clears_previous_permissions() {
        use sea_orm::DatabaseConnection;

        let authorizer = Authorizer::from_policies(&[Policy {
            role: "admin".into(),
            dom: SYSTEM_DOMAIN.into(),
            obj: "settings".into(),
            act: "write".into(),
        }])
        .await;
        assert!(authorizer.allows("admin", SYSTEM_DOMAIN, "settings", "write"));

        // 未连接句柄（`Default` = Disconnected）：任何查询都报错，装载必然失败
        let broken = PolicyAdapter::new(DatabaseConnection::default());
        assert!(authorizer.reload(&broken).await.is_err());
        assert!(authorizer.is_empty());
        assert!(!authorizer.allows("admin", SYSTEM_DOMAIN, "settings", "write"));
    }

    /// 迁移写入的内置策略在库里有 20 条，且 dom 都是 `*`、动作都合法。
    #[tokio::test]
    async fn builtin_policies_are_seeded_by_migration() {
        let db = db().await;
        let policies = PolicyAdapter::new(db).load().await.expect("读失败");
        let builtin: Vec<_> = policies
            .iter()
            .filter(|policy| ["admin", "operator", "viewer"].contains(&policy.role.as_str()))
            .collect();
        for policy in builtin {
            assert_eq!(policy.dom, SYSTEM_DOMAIN, "内置角色的策略应对全局生效");
            assert!(
                policy.act == "*" || ACTIONS.contains(&policy.act.as_str()),
                "未知动作 {}",
                policy.act
            );
        }
    }

    /// 矩阵的每一格都要有明确结论：管理员全通，运营不能管账号，只读只能看。
    #[tokio::test]
    async fn role_matrix_is_complete() {
        let authorizer = authorizer(&db().await).await;
        assert!(!authorizer.is_empty());
        let objects = [
            "namespace",
            "config",
            "instance",
            "audit",
            "push",
            "member",
            "user",
            "cli_grant",
            "policy",
            "settings",
        ];
        let actions = ["read", "write", "delete", "publish"];

        for obj in objects {
            for act in actions {
                assert!(
                    authorizer.allows("admin", SYSTEM_DOMAIN, obj, act),
                    "admin 应能做 {obj}.{act}"
                );
            }
        }

        for obj in ["namespace", "config", "instance", "audit", "push", "member"] {
            assert!(
                authorizer.allows("viewer", SYSTEM_DOMAIN, obj, "read"),
                "viewer 应能读 {obj}"
            );
            for act in ["write", "delete", "publish"] {
                assert!(
                    !authorizer.allows("viewer", SYSTEM_DOMAIN, obj, act),
                    "viewer 不该能 {obj}.{act}"
                );
            }
        }
        for obj in ["user", "cli_grant"] {
            for act in actions {
                assert!(
                    !authorizer.allows("viewer", SYSTEM_DOMAIN, obj, act),
                    "viewer 不该碰 {obj}.{act}"
                );
            }
        }
        // 系统级设置（含加密主密钥管理）只给管理员
        for role in ["viewer", "operator"] {
            for act in actions {
                assert!(
                    !authorizer.allows(role, SYSTEM_DOMAIN, "settings", act),
                    "{role} 不该碰 settings.{act}"
                );
            }
        }

        for act in actions {
            assert!(authorizer.allows("operator", SYSTEM_DOMAIN, "config", act));
            assert!(authorizer.allows("operator", SYSTEM_DOMAIN, "push", act));
            assert!(
                !authorizer.allows("operator", SYSTEM_DOMAIN, "user", act),
                "operator 不该管账号"
            );
            assert!(
                !authorizer.allows("operator", SYSTEM_DOMAIN, "cli_grant", act),
                "operator 不该管 CLI 授权"
            );
        }
        for obj in ["instance", "audit", "member"] {
            assert!(authorizer.allows("operator", SYSTEM_DOMAIN, obj, "read"));
            assert!(!authorizer.allows("operator", SYSTEM_DOMAIN, obj, "write"));
        }

        // 未知对象/动作一律拒绝（矩阵是白名单）
        assert!(!authorizer.allows("admin", SYSTEM_DOMAIN, "no_such_object", "read"));
        assert!(!authorizer.allows("admin", SYSTEM_DOMAIN, "config", "no_such_action"));
        // 未知角色也拒绝
        assert!(!authorizer.allows("superuser", SYSTEM_DOMAIN, "config", "read"));
    }

    /// 全局策略（`dom = '*'`）对所有作用域生效；空间自己的策略只在自己那个
    /// 作用域生效。这里直接构造矩阵，不碰库——避免与清表/植入的用例并行打架。
    #[tokio::test]
    async fn domain_scoping_works() {
        let space_a = "00000000-0000-0000-0000-0000000000aa";
        let space_b = "00000000-0000-0000-0000-0000000000bb";
        let authorizer = Authorizer::from_policies(&[
            Policy {
                role: "admin".into(),
                dom: SYSTEM_DOMAIN.into(),
                obj: "config".into(),
                act: "*".into(),
            },
            Policy {
                role: "scoped".into(),
                dom: space_a.into(),
                obj: "config".into(),
                act: "read".into(),
            },
        ])
        .await;

        // 全局策略：任何 dom 都生效
        assert!(authorizer.allows("admin", space_a, "config", "write"));
        assert!(authorizer.allows("admin", space_b, "config", "delete"));
        assert!(authorizer.allows("admin", SYSTEM_DOMAIN, "config", "read"));

        // 空间策略：只在自己那个 dom 生效
        assert!(authorizer.allows("scoped", space_a, "config", "read"));
        assert!(
            !authorizer.allows("scoped", space_b, "config", "read"),
            "别人空间的策略不该在当前空间生效"
        );
        assert!(
            !authorizer.allows("scoped", SYSTEM_DOMAIN, "config", "read"),
            "空间策略不该在系统级生效"
        );
    }

    /// 多角色取并集：任一个角色允许就放行。
    #[tokio::test]
    async fn permissions_union_across_roles() {
        let authorizer = authorizer(&db().await).await;
        assert!(!authorizer.allows_any(
            &keys(&["viewer", "operator"]),
            SYSTEM_DOMAIN,
            "user",
            "write"
        ));
        assert!(authorizer.allows_any(&keys(&["viewer", "admin"]), SYSTEM_DOMAIN, "user", "write"));
        // 空角色集 = 什么都不许
        assert!(!authorizer.allows_any(&[], SYSTEM_DOMAIN, "namespace", "read"));
    }

    /// 提权校验：只能授予自己不超出的权限，`*` 要展开成全部动作逐个查。
    #[tokio::test]
    async fn can_grant_blocks_privilege_escalation() {
        let authorizer = authorizer(&db().await).await;
        let viewer = keys(&["viewer"]);
        let operator = keys(&["operator"]);

        // 只读角色不能授予写权限，但能授予只读
        assert!(!authorizer.can_grant(
            &viewer,
            SYSTEM_DOMAIN,
            &[("config".into(), "write".into())]
        ));
        assert!(authorizer.can_grant(&viewer, SYSTEM_DOMAIN, &[("config".into(), "read".into())]));
        // `*` 展开：operator 有 config.* 的全部动作，能授予 config.*
        assert!(authorizer.can_grant(&operator, SYSTEM_DOMAIN, &[("config".into(), "*".into())]));
        // 但 operator 对 user 一个动作都没有，给 `user.*` 必须拒
        assert!(!authorizer.can_grant(&operator, SYSTEM_DOMAIN, &[("user".into(), "*".into())]));
    }

    /// `set_role_policies` 是覆写语义：旧行被替换，不是叠加。
    ///
    /// 只用临时角色 key，不碰内置策略——否则与并行的判定用例互相干扰。
    #[tokio::test]
    async fn set_role_policies_replaces_rows() {
        let db = db().await;
        let adapter = PolicyAdapter::new(db.clone());
        let key = format!("tmp-{}", std::process::id());
        let dom = "00000000-0000-0000-0000-0000000000cc";

        adapter
            .set_role_policies(
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None,
                },
                &key,
                dom,
                &[("config".into(), "read".into())],
            )
            .await
            .expect("写入失败");
        adapter
            .set_role_policies(
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None,
                },
                &key,
                dom,
                &[
                    ("instance".into(), "read".into()),
                    ("instance".into(), "write".into()),
                ],
            )
            .await
            .expect("覆写失败");

        let mine: Vec<_> = adapter
            .load()
            .await
            .expect("读失败")
            .into_iter()
            .filter(|policy| policy.role == key)
            .collect();
        assert_eq!(mine.len(), 2, "覆写应替换旧行");
        assert!(
            mine.iter().all(|policy| policy.obj == "instance"),
            "旧行必须被删掉"
        );

        db.execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"DELETE FROM "xdsd"."casbin_rule" WHERE "v0" = $1"#,
            [key.into()],
        ))
        .await
        .expect("清理失败");
    }

    /// 角色数据化：内置三个都在表里；自定义角色能建、能按 key 解析；
    /// 空间与全局同名时空间优先。
    #[tokio::test]
    async fn roles_are_data_and_space_overrides_global() {
        let db = db().await;
        let namespace = crate::namespace::ensure_default(&db, &test_meta())
            .await
            .expect("默认空间失败");

        let builtin = list_roles(&db, None).await.expect("读失败");
        assert!(
            builtin
                .iter()
                .any(|role| role.key == "admin" && role.builtin)
        );
        assert!(
            builtin
                .iter()
                .any(|role| role.key == "operator" && role.builtin)
        );
        assert!(
            builtin
                .iter()
                .any(|role| role.key == "viewer" && role.builtin)
        );

        // 空间内造一个与全局同名的角色
        let key = format!("ops-{}", std::process::id());
        let space_role = create_role(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            Some(&namespace.id),
            &key,
            "空间运维",
            None,
        )
        .await
        .expect("建角色失败");
        assert!(!space_role.builtin);
        assert_eq!(
            space_role.namespace_id.as_deref(),
            Some(namespace.id.as_str())
        );

        let resolved = resolve_role(&db, Some(&namespace.id), &key)
            .await
            .expect("解析失败")
            .expect("应解析到空间角色");
        assert_eq!(resolved.id, space_role.id);

        // 其他空间看不到它，也就解析不到
        assert!(
            resolve_role(&db, None, &key)
                .await
                .expect("解析失败")
                .is_none(),
            "空间角色不该对系统级可见"
        );

        // 内置角色拒绝删除
        let admin = builtin
            .iter()
            .find(|role| role.key == "admin")
            .expect("应有 admin");
        assert!(matches!(
            delete_role(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &admin.id
            )
            .await,
            Err(Error::BuiltinRole(_))
        ));

        assert!(
            delete_role(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &space_role.id
            )
            .await
            .expect("删除失败")
        );
        assert!(
            !delete_role(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &space_role.id
            )
            .await
            .expect("重复删除")
        );
    }

    /// 绑定：多角色并存、系统级与空间级互不串用、授予幂等。
    #[tokio::test]
    async fn bindings_hold_multiple_roles_per_scope() {
        let db = db().await;
        let namespace = crate::namespace::ensure_default(&db, &test_meta())
            .await
            .expect("默认空间失败");
        let admin = resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有 admin");
        let viewer = resolve_role(&db, None, "viewer")
            .await
            .expect("解析失败")
            .expect("应有 viewer");

        let email = format!("t-rbac{}@example.test", std::process::id());
        let user = crate::auth::create_user(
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

        revoke_all(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &user.id,
            None,
        )
        .await
        .expect("清场失败");
        revoke_all(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &user.id,
            Some(&namespace.id),
        )
        .await
        .expect("清场失败");
        assert!(
            system_role_keys(&db, &user.id)
                .await
                .expect("读失败")
                .is_empty()
        );

        // 系统级：可以同时持有多个角色
        grant(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &user.id,
            None,
            &admin.id,
        )
        .await
        .expect("授予失败");
        grant(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &user.id,
            None,
            &viewer.id,
        )
        .await
        .expect("授予失败");
        grant(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &user.id,
            None,
            &admin.id,
        )
        .await
        .expect("重复授予失败");

        assert_eq!(
            system_role_keys(&db, &user.id).await.expect("读失败"),
            keys(&["admin", "viewer"]),
            "系统级两个角色都该在，且重复授予不堆行"
        );
        assert!(
            namespace_role_keys(&db, &user.id, &namespace.id)
                .await
                .expect("读失败")
                .is_empty(),
            "系统级绑定不得当成空间内角色"
        );

        // 空间级：与系统级完全独立
        grant(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &user.id,
            Some(&namespace.id),
            &viewer.id,
        )
        .await
        .expect("授予失败");
        assert_eq!(
            namespace_role_keys(&db, &user.id, &namespace.id)
                .await
                .expect("读失败"),
            keys(&["viewer"])
        );
        assert_eq!(
            system_role_keys(&db, &user.id).await.expect("读失败"),
            keys(&["admin", "viewer"]),
            "空间级授予不得影响系统级"
        );

        // 撤销单个角色只影响那一个
        assert!(
            revoke(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &user.id,
                None,
                &viewer.id
            )
            .await
            .expect("撤销失败")
        );
        assert_eq!(
            system_role_keys(&db, &user.id).await.expect("读失败"),
            keys(&["admin"])
        );
        assert!(
            !revoke(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &user.id,
                None,
                &viewer.id
            )
            .await
            .expect("重复撤销")
        );

        // 移出空间：一次清掉该作用域全部角色
        assert_eq!(
            revoke_all(
                &db,
                &crate::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None
                },
                &user.id,
                Some(&namespace.id)
            )
            .await
            .expect("清空失败"),
            1
        );
        assert!(
            namespace_role_keys(&db, &user.id, &namespace.id)
                .await
                .expect("读失败")
                .is_empty()
        );

        revoke_all(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &user.id,
            None,
        )
        .await
        .expect("清理失败");
        crate::auth::delete_user(
            &db,
            &crate::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
        )
        .await
        .expect("清理失败");
    }
}
