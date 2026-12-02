//! 与 registry 接口（`/api/v1`）通信。
//!
//! 所有请求都带 `Authorization: Bearer <token>`；令牌要么是人的会话令牌
//! （`xdsd login` 换来的），要么是 CLI 通道令牌（ctl 写进本地配置的）。
//! 选哪一个由 `main` 决定，这里只负责发请求。
//!
//! JSON 形状由服务端的 DTO 定义；CLI 只声明自己读得懂的字段，多出来的一律忽略。

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// 账号行（与服务端 `UserView` 对应）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserRow {
    pub id: String,
    pub email: String,
    pub nickname: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UserList {
    pub users: Vec<UserRow>,
}

#[derive(Debug, Serialize)]
pub struct NewUser<'a> {
    pub email: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nickname: Option<&'a str>,
    pub password: &'a str,
}

#[derive(Debug, Serialize)]
pub struct NewPassword<'a> {
    pub password: &'a str,
}

#[derive(Debug, Serialize)]
pub struct NewState {
    pub disabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenResponse {
    pub token: String,
    pub expires_at: String,
    pub kind: String,
    pub user: UserRow,
}

/// 服务端错误体：`{ "error": { "code", "message" } }`
#[derive(Debug, Deserialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Debug, Deserialize)]
struct ErrorDetail {
    code: String,
    message: String,
}

/// 一次失败的请求，`code` 取服务端的错误码（拿不到就是 `http_<status>`）。
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl ApiError {
    pub fn is_unauthorized(&self) -> bool {
        self.status == 401
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}（HTTP {}，{}）", self.message, self.status, self.code)
    }
}

impl std::error::Error for ApiError {}

fn agent() -> ureq::Agent {
    // 4xx/5xx 不要变成 Err：那样就读不到服务端的错误体，只能报「HTTP 409」
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(std::time::Duration::from_secs(15)))
        .build();
    ureq::Agent::new_with_config(config)
}

fn endpoint(base: &str, path: &str) -> String {
    format!("{}/api/v1{path}", base.trim_end_matches('/'))
}

/// 把服务端的错误响应折成 `ApiError`；不是 JSON 就退回原文（可能是网关的 HTML）。
fn parse_error(status: u16, raw: &str) -> ApiError {
    let parsed: Option<ErrorBody> = serde_json::from_str(raw).ok();
    match parsed {
        Some(ErrorBody { error }) => ApiError {
            status,
            code: error.code,
            message: error.message,
        },
        None => ApiError {
            status,
            code: format!("http_{status}"),
            message: if raw.trim().is_empty() {
                "服务端未返回错误信息".to_string()
            } else {
                raw.trim().to_string()
            },
        },
    }
}

fn decode<T: DeserializeOwned>(status: u16, body: &mut ureq::Body) -> Result<T, ApiError> {
    if !(200..300).contains(&status) {
        let raw = body.read_to_string().unwrap_or_default();
        return Err(parse_error(status, &raw));
    }
    body.read_json::<T>().map_err(|err| ApiError {
        status,
        code: "decode".to_string(),
        message: format!("响应无法解析：{err}"),
    })
}

/// 只关心成功与否的请求：2xx 直接通过，**不解析响应体**（204 根本没有 body）。
fn decode_empty(status: u16, body: &mut ureq::Body) -> Result<(), ApiError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let raw = body.read_to_string().unwrap_or_default();
    Err(parse_error(status, &raw))
}

fn transport(err: ureq::Error) -> ApiError {
    ApiError {
        status: 0,
        code: "network".to_string(),
        message: format!("连不上服务端：{err}"),
    }
}

fn get<T: DeserializeOwned>(base: &str, path: &str, token: &str) -> Result<T, ApiError> {
    let mut response = agent()
        .get(&endpoint(base, path))
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(transport)?;
    let status = response.status().as_u16();
    decode(status, response.body_mut())
}

fn post<T: DeserializeOwned>(
    base: &str,
    path: &str,
    token: &str,
    body: &impl Serialize,
) -> Result<T, ApiError> {
    let mut response = agent()
        .post(&endpoint(base, path))
        .header("Authorization", &format!("Bearer {token}"))
        .send_json(body)
        .map_err(transport)?;
    let status = response.status().as_u16();
    decode(status, response.body_mut())
}

fn post_empty(base: &str, path: &str, token: &str, body: &impl Serialize) -> Result<(), ApiError> {
    let mut response = agent()
        .post(&endpoint(base, path))
        .header("Authorization", &format!("Bearer {token}"))
        .send_json(body)
        .map_err(transport)?;
    let status = response.status().as_u16();
    decode_empty(status, response.body_mut())
}

fn delete(base: &str, path: &str, token: &str) -> Result<(), ApiError> {
    let mut response = agent()
        .delete(&endpoint(base, path))
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(transport)?;
    let status = response.status().as_u16();
    decode_empty(status, response.body_mut())
}

/// 邮箱 + 口令换令牌（免鉴权）。这是**人**的路径，CLI 通道不走这里。
pub fn login(base: &str, email: &str, password: &str) -> Result<TokenResponse, ApiError> {
    let mut response = agent()
        .post(&endpoint(base, "/auth/token"))
        .send_json(serde_json::json!({ "email": email, "password": password }))
        .map_err(transport)?;
    let status = response.status().as_u16();
    decode(status, response.body_mut())
}

pub fn list_users(base: &str, token: &str) -> Result<Vec<UserRow>, ApiError> {
    let list: UserList = get(base, "/users", token)?;
    Ok(list.users)
}

pub fn create_user(base: &str, token: &str, body: &NewUser<'_>) -> Result<UserRow, ApiError> {
    post(base, "/users", token, body)
}

pub fn set_password(
    base: &str,
    token: &str,
    key: &str,
    body: &NewPassword<'_>,
) -> Result<(), ApiError> {
    post_empty(base, &format!("/users/{key}/password"), token, body)
}

pub fn set_state(base: &str, token: &str, key: &str, body: &NewState) -> Result<(), ApiError> {
    post_empty(base, &format!("/users/{key}/state"), token, body)
}

pub fn delete_user(base: &str, token: &str, key: &str) -> Result<(), ApiError> {
    delete(base, &format!("/users/{key}"), token)
}
