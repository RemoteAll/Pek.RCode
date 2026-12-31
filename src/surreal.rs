//! SurrealDB 驱动：SurrealQL 原生（HTTP `POST /sql`）。
//!
//! SurrealDB 不是 MySQL 协议库：它的原生语言是 SurrealQL（多模型：文档 / 图 / 向量 / 全文）。
//! 本驱动直接把 ORM 生成的语句当 **SurrealQL** 发送（不是 SQL 子集翻译）：
//!
//! - 连接：**首选 WebSocket `/rpc`**（官方 SDK 默认引擎，连接级 `signin` 会话 + 128 MiB 单帧 +
//!   真交互事务，见 [`crate::surreal_ws`]）；WS 握手/建连失败时**自动回退 HTTP `/sql`**，
//!   连接串写 `Transport=http` 可强制只走 HTTP；
//!   HTTP 路径的鉴权也是先 `POST /signin` 换 JWT 再 `Authorization: Bearer`
//!   （HTTP `/sql` 用 Basic 时每个请求都要跑一次 argon2：`surrealdb/core/src/iam/verify.rs`
//!   的 `verify_pass`，默认 m=19 MiB / t=2 且同步阻塞工作线程；401 时自动重换一次，换不到退 Basic）；
//!   `GET /version` 返回形如 `surrealdb-4.1.0-nightly-...` 的版本串；
//! - 参数：HTTP 接口没有绑定参数协议 → [`crate::http::inline_params`] 内联为 SurrealQL 字面量
//!   （`LiteralStyle::Surreal`，值全部来自 `DbValue` 并严格转义）；
//! - 响应：`[{"status":"OK|ERR","time":"…","result":…}]`（按语句逐条）；`ERR` 时 `result` 为错误文本；
//! - 行：每条记录是一个 JSON 对象（带 `id` record id），列名取各行 key 的并集（按首次出现顺序）；
//! - 自增主键：SurrealDB 没有 MySQL 式自增；建表时自增列用
//!   `DEFINE SEQUENCE` + 字段 `DEFAULT sequence::nextval('seq_…')`，
//!   `INSERT` 返回被插入的记录 → [`SqlSession::insert_and_get_identity`] 从返回记录里回读 `Id`；
//! - 事务：WS 路径是真交互事务（`begin` → 请求带 `txn` → `commit` / `cancel`）；
//!   HTTP 路径每个请求独立，`begin/commit/rollback` 为占位。需要 HTTP 下的事务时请把
//!   `BEGIN TRANSACTION; …; COMMIT TRANSACTION;` 放进同一个请求（`Session::query`）。
//!
//! - **批量大小**：`POST /sql` 的请求体上限默认 **1 MiB**
//!   （`SURREAL_HTTP_MAX_SQL_BODY_SIZE`，见 `surrealdb/server/src/cnf/mod.rs`）；实测 1023 KiB → 200、
//!   1099 KiB → `HTTP 413 length limit exceeded`。故批量写入批大小取
//!   [`crate::batch::SURREAL_INSERT_BATCH_SIZE`]（500 行），不要用默认的 5000。
//!
//! 线程模型：同步阻塞（`ureq` + 自写 WebSocket 客户端；HTTP 的 `Agent` 全局复用 → keep-alive），
//! 与其它 HTTP 型驱动（ClickHouse / TDengine / InfluxDB）一致。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value as Json;

use crate::dal::ConnectionString;
use crate::dialect::DatabaseKind;
use crate::error::{Error, Result};
use crate::http::{LiteralStyle, get_text_auth, inline_params, post_json, post_text_headers_bearer};
use crate::session::{RowSet, SqlSession};
use crate::surreal_ws::{WsClient, WsFail};
use crate::value::DbValue;

/// SurrealDB 会话。
pub struct SurrealSession {
    settings: SurrealSettings,
    /// 是否已在服务端确保 ns/db 存在（SurrealDB 4.x 不再隐式建库：ns/db 不存在时
    /// `INFO FOR DB` / `DEFINE TABLE` 全部报 `NotFound`）。首次请求前补一次 `DEFINE …​ IF NOT EXISTS`。
    ensured: AtomicBool,
    /// 会话令牌状态（`/signin` 换来的 JWT），见 [`AuthState`]（仅 HTTP 路径用）。
    auth: Mutex<AuthState>,
    /// WebSocket `/rpc` 连接状态（默认传输）。
    ws: Mutex<WsState>,
    /// 是否在显式事务中（`begin` / `commit` / `rollback` 维护）——并行批量写靠它判定。
    in_tx: AtomicBool,
}

/// WebSocket 状态：未建连 → 首次调用时建；断连自动重连一次；握手/鉴权失败则永久回退 HTTP。
#[derive(Default)]
struct WsState {
    conn: Option<WsClient>,
    /// `true` = WebSocket 不可用（已回退 HTTP，不再尝试）
    disabled: bool,
}

/// 令牌状态机：`tried == false` 表示还没试过 `/signin`；`token == None && tried` 表示换不到
/// （账号口令不被 `/signin` 接受）→ 之后一律走 Basic，不再反复探测。
#[derive(Default)]
struct AuthState {
    token: Option<String>,
    tried: bool,
}

/// 连接设置。
#[derive(Debug, Clone, PartialEq)]
struct SurrealSettings {
    /// 基础 URL（`http://host:port`，不含尾斜杠）
    base_url: String,
    /// WebSocket 目标（`host`, `port`）；`None` = base_url 是 https（自写 WS 客户端不支持 TLS）
    /// 或连接串写了 `Transport=http`
    ws_target: Option<(String, u16)>,
    /// 命名空间（`surreal-ns` 头）
    namespace: String,
    /// 数据库（`surreal-db` 头）
    database: String,
    /// 用户名
    user: String,
    /// 密码
    password: String,
    /// 请求超时
    timeout: Duration,
}

impl SurrealSession {
    /// 按 XCode 风格连接串打开。
    pub fn open(conn_str: &ConnectionString) -> Result<Self> {
        Ok(Self {
            settings: parse_settings(conn_str)?,
            ensured: AtomicBool::new(false),
            auth: Mutex::new(AuthState::default()),
            ws: Mutex::new(WsState::default()),
            in_tx: AtomicBool::new(false),
        })
    }

    /// 首次请求前确保名字空间 / 库存在（`DEFINE NAMESPACE/DATABASE IF NOT EXISTS`，幂等）。
    ///
    /// 实测（SurrealDB 4.1.0-nightly）：带指向不存在 ns/db 的 `surreal-ns` / `surreal-db` 头
    /// 单独发这两条 `DEFINE … IF NOT EXISTS` **可以成功**（不必先切上下文）。
    fn ensure_scope(&self) -> Result<()> {
        if self.ensured.load(Ordering::Acquire) {
            return Ok(());
        }
        let sql = format!(
            "DEFINE NAMESPACE IF NOT EXISTS {}; DEFINE DATABASE IF NOT EXISTS {}",
            quote_ident(&self.settings.namespace),
            quote_ident(&self.settings.database)
        );
        let results = self.raw_statements(&sql)?;
        // 失败不致命（可能是无权限建库）；后续语句自己会报错，这里只把错误原样抛给调用方
        let _ = last_ok_result(&results, "确保名字空间/库存在")?;
        self.ensured.store(true, Ordering::Release);
        Ok(())
    }

    /// 发一组语句（不做 ensure、不内联参数）：**WS 优先**，WS 不可用/断开后回退 HTTP `/sql`。
    fn raw_statements(&self, sql: &str) -> Result<Vec<StmtResult>> {
        if let Some(outcome) = self.ws_rpc("query", serde_json::json!([sql])) {
            return outcome.map(parse_statements_value);
        }
        let text = self.post_sql(sql)?;
        parse_statements(&text)
    }

    /// 在 WebSocket `/rpc` 上调一个方法（`query` / `insert` 等）。
    ///
    /// 返回 `None` 表示「WS 不可用，调用方改用 HTTP」（没配 WS 目标，或握手/鉴权失败）；
    /// 返回 `Some(Err)` 是服务端业务错误（如语法错、类型不符），不回退。
    fn ws_rpc(&self, method: &str, params: Json) -> Option<Result<Json>> {
        let mut state = self.ws.lock().unwrap_or_else(|e| e.into_inner());
        if state.disabled {
            return None;
        }
        let settings = &self.settings;
        let Some((host, port)) = settings.ws_target.clone() else {
            state.disabled = true;
            return None;
        };
        // 最多两轮：首轮发现断连就重连重试一次
        for attempt in 0..2 {
            if state.conn.is_none() {
                match WsClient::connect(
                    &host,
                    port,
                    &settings.namespace,
                    &settings.database,
                    &settings.user,
                    &settings.password,
                    settings.timeout,
                ) {
                    Ok(conn) => state.conn = Some(conn),
                    Err(fail) => {
                        // 建连/鉴权失败：永久回退 HTTP（不反复重试，避免每个请求多一次超时）
                        state.disabled = true;
                        eprintln!(
                            "SurrealDB WebSocket 建连失败，改用 HTTP /sql（后续不再尝试 WS）：{}（{host}:{port} ns={} db={} 用户={}）",
                            fail.into_error("建连").to_string(),
                            settings.namespace,
                            settings.database,
                            settings.user
                        );
                        return None;
                    }
                }
            }
            let Some(conn) = state.conn.as_mut() else {
                state.disabled = true;
                return None;
            };
            match conn.call(method, params.clone()) {
                Ok(value) => return Some(Ok(value)),
                Err(WsFail::Server(err)) => return Some(Err(err)),
                Err(WsFail::Connection(msg)) => {
                    state.conn = None;
                    if attempt == 1 {
                        // 重连一次仍断：本次请求回退 HTTP（下次再试 WS）
                        eprintln!(
                            "SurrealDB WebSocket 调用失败（method={method}），本次回退 HTTP /sql：{msg}（ns={} db={}）",
                            settings.namespace, settings.database
                        );
                        return None;
                    }
                }
            }
        }
        None
    }

    /// WS 是否可用（配置了 WS 目标且未被禁用）——「原生能力」（批量插入/事务）的前置判定。
    fn ws_enabled(&self) -> bool {
        if self.settings.ws_target.is_none() {
            return false;
        }
        let state = self.ws.lock().unwrap_or_else(|e| e.into_inner());
        !state.disabled
    }

    /// 在 WS 连接上跑一件事（事务控制用）；没连上返回 `Ok(())`（HTTP 路径下 begin/commit 是空操作）。
    fn ws_control(&self, action: &str) -> Result<()> {
        let mut state = self.ws.lock().unwrap_or_else(|e| e.into_inner());
        if state.disabled {
            return Ok(());
        }
        let Some(conn) = state.conn.as_mut() else {
            return Ok(());
        };
        let outcome = match action {
            "begin" => conn.begin(),
            "commit" => conn.commit(),
            _ => conn.rollback(),
        };
        match outcome {
            Ok(()) => {
                // 维护事务标记（`in_transaction()` 供并行批量写判定）
                self.in_tx.store(action == "begin", Ordering::Release);
                Ok(())
            }
            Err(WsFail::Server(err)) => Err(err),
            Err(WsFail::Connection(msg)) => {
                // 连接断了：丢掉连接（事务随之作废），报错给调用方
                state.conn = None;
                Err(Error::Db(format!(
                    "SurrealDB 事务 {action} 失败（WebSocket 连接中断）：{msg}"
                )))
            }
        }
    }

    /// 发一次 `POST /sql`：优先 Bearer 令牌；令牌被拒（HTTP 401，多为过期）时清掉重换一次。
    fn post_sql(&self, sql: &str) -> Result<String> {
        let url = format!("{}/sql", self.settings.base_url);
        let headers = [
            ("surreal-ns", self.settings.namespace.as_str()),
            ("surreal-db", self.settings.database.as_str()),
        ];
        let auth = Some((self.settings.user.as_str(), self.settings.password.as_str()));
        let token = self.bearer();
        match post_text_headers_bearer(
            &url,
            sql,
            auth,
            token.as_deref(),
            &headers,
            self.settings.timeout,
        ) {
            Ok(text) => Ok(text),
            Err(err) if token.is_some() && is_unauthorized(&err) => {
                // 令牌过期 / 被吊销：清掉再换一次；仍失败就把错误透传（此时已是 Basic 或新令牌）
                self.reset_token();
                let token = self.bearer();
                post_text_headers_bearer(
                    &url,
                    sql,
                    auth,
                    token.as_deref(),
                    &headers,
                    self.settings.timeout,
                )
            }
            Err(err) => Err(err),
        }
    }

    /// 当前可用令牌（首次调用时才去 `/signin`；换不到则返回 `None` 走 Basic）。
    fn bearer(&self) -> Option<String> {
        let mut state = self.auth.lock().unwrap_or_else(|e| e.into_inner());
        if !state.tried {
            state.tried = true;
            state.token = self.signin();
        }
        state.token.clone()
    }

    /// 令牌失效后重置（下一次请求会重新 `/signin`）。
    fn reset_token(&self) {
        let mut state = self.auth.lock().unwrap_or_else(|e| e.into_inner());
        state.token = None;
        state.tried = false;
    }

    /// `POST /signin` 换 JWT。按 root → 名字空间级 → 库级 依次尝试（请求体形状不同，见
    /// [`signin_bodies`]）；三种都不行就返回 `None`，调用方退回 Basic 鉴权。
    fn signin(&self) -> Option<String> {
        let url = format!("{}/signin", self.settings.base_url);
        for body in signin_bodies(&self.settings) {
            let Ok(text) = post_json(&url, &body, None, self.settings.timeout) else {
                continue;
            };
            if let Some(token) = parse_signin_token(&text) {
                return Some(token);
            }
        }
        None
    }

    /// 执行 SurrealQL 语句文本（先确保 ns/db 存在），返回每条语句的结果。
    fn run(&self, sql: &str) -> Result<Vec<StmtResult>> {
        self.ensure_scope()?;
        self.raw_statements(sql)
    }

    /// 服务端版本（`GET /version` → `surrealdb-4.1.0-nightly-…`）。
    pub fn server_version(&self) -> Result<String> {
        let token = self.bearer();
        let auth = if token.is_some() {
            None
        } else {
            Some((self.settings.user.as_str(), self.settings.password.as_str()))
        };
        get_text_auth(
            &format!("{}/version", self.settings.base_url),
            auth,
            token.as_deref(),
            self.settings.timeout,
            None,
        )
    }
}

/// 该值能否**无损**表达成 JSON（走 WS `insert` RPC 的前提；实测 SCHEMAFULL 接受度见
/// [`SurrealSession::can_insert_rows_native`] 的注释）。
fn json_safe(value: &DbValue) -> bool {
    match value {
        DbValue::Null | DbValue::Bool(_) | DbValue::Int(_) | DbValue::Float(_) => true,
        DbValue::Text(_) => true,
        DbValue::DateTime(_) => true,
        DbValue::Decimal(v) => decimal_lossless_f64(v).is_some(),
        // 实测 bytes 列拒 base64 字符串 → 含二进制的批走 SQL 文本（`encoding::base64::decode(…)`）
        DbValue::Blob(_) => false,
    }
}

/// `Decimal` → `f64`，**仅当数值完全无损**（`0.10` 与 `0.1` 视为相等；超过 f64 精度返回 `None`）。
fn decimal_lossless_f64(value: &rust_decimal::Decimal) -> Option<f64> {
    let text = value.to_string();
    let parsed: f64 = text.parse().ok()?;
    if !parsed.is_finite() {
        return None;
    }
    let back: rust_decimal::Decimal = format!("{parsed}").parse().ok()?;
    (back == *value).then_some(parsed)
}

/// `DbValue` → JSON（WS RPC 负载；`Null` 由调用方跳过，不写键）。
///
/// - 文本若形如向量字面量（`[1,0,0,0]`，驱动把向量列存成文本）→ 展开成 JSON 数组，
///   否则 `array<float,N>` 列会因类型不符被拒（与 SQL 路径的 `surreal_vector_literal` 同口径）；
/// - 时间 → ISO 8601 字符串（`2026-12-31T10:00:00.0000000Z`），实测可被 `datetime` 列接受；
/// - 小数 → f64 数字（调用方已用 [`decimal_lossless_f64`] 保证无损）。
fn dbvalue_to_json(value: &DbValue) -> Json {
    match value {
        DbValue::Null => Json::Null,
        DbValue::Bool(v) => Json::Bool(*v),
        DbValue::Int(v) => Json::from(*v),
        DbValue::Float(v) => serde_json::Number::from_f64(*v)
            .map_or(Json::Null, Json::Number),
        DbValue::Decimal(v) => decimal_lossless_f64(v)
            .and_then(serde_json::Number::from_f64)
            .map_or(Json::Null, Json::Number),
        DbValue::Text(v) => vector_text_to_json(v).unwrap_or_else(|| Json::String(v.clone())),
        DbValue::DateTime(v) => {
            let text = crate::value::format_datetime(v).replacen(' ', "T", 1);
            Json::String(format!("{text}Z"))
        }
        DbValue::Blob(v) => Json::String(dhrust::sign::base64_encode(v)),
    }
}

/// 文本若是向量字面量（`[1, 0, 0, 0]`，全是数字）→ JSON 数组。
fn vector_text_to_json(text: &str) -> Option<Json> {
    let trimmed = text.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return None;
    }
    let parsed: Json = serde_json::from_str(trimmed).ok()?;
    let items = parsed.as_array()?;
    if items.is_empty() || !items.iter().all(Json::is_number) {
        return None;
    }
    Some(parsed)
}

/// 是否 HTTP 401（令牌过期 / 无效）。
fn is_unauthorized(err: &Error) -> bool {
    matches!(err, Error::Db(msg) if msg.starts_with("HTTP 401"))
}

/// `/signin` 的请求体候选（SurrealDB 按 `ns` / `db` 是否出现决定校验 root / 名字空间级 / 库级用户，
/// 多带一个字段就会按更低一级校验而失败 → 必须逐个形状试）。
fn signin_bodies(settings: &SurrealSettings) -> Vec<String> {
    let user = Json::String(settings.user.clone());
    let pass = Json::String(settings.password.clone());
    let mut bodies = Vec::with_capacity(3);
    // root 级：不带 ns / db
    bodies.push(serde_json::json!({ "user": user, "pass": pass }).to_string());
    // 名字空间级
    bodies.push(
        serde_json::json!({ "user": user, "pass": pass, "ns": settings.namespace }).to_string(),
    );
    // 库级
    bodies.push(
        serde_json::json!({ "user": user, "pass": pass, "ns": settings.namespace, "db": settings.database })
            .to_string(),
    );
    bodies
}

/// 解析 `/signin` 响应。
///
/// 实测（SurrealDB 4.1.0-nightly）：`POST /signin` 返回
/// `{"code":200,"details":"Authentication succeeded","token":"<jwt>"}`；
/// 早期版本直接返回 JWT 字符串，`WITH REFRESH` 的 record 用户返回 `{"access":…,"refresh":…}`
/// → 三种形状都认（`token` / `access` / 裸字符串）。
fn parse_signin_token(text: &str) -> Option<String> {
    let value: Json = serde_json::from_str(text.trim()).ok()?;
    match value {
        Json::String(token) if !token.is_empty() => Some(token),
        Json::Object(map) => ["token", "access"]
            .iter()
            .find_map(|key| map.get(*key).and_then(Json::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

/// 单条语句的结果（`/sql` 响应数组的一项）。
#[derive(Debug, Clone, PartialEq)]
pub struct StmtResult {
    /// 是否成功（`status == "OK"`）
    pub ok: bool,
    /// 结果（成功时是值，失败时是错误消息文本）
    pub result: Json,
    /// 失败时的错误消息
    pub error: Option<String>,
}

/// 解析 `/sql`（或 WS `query`）响应：`[{"status":"OK","result":…}, …]`。
pub fn parse_statements(text: &str) -> Result<Vec<StmtResult>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let value: Json = serde_json::from_str(trimmed)
        .map_err(|e| Error::Db(format!("SurrealDB 响应不是合法 JSON：{e}；响应片段：{}", snippet(trimmed))))?;
    Ok(parse_statements_value(value))
}

/// 把已解析的 JSON 当语句结果数组处理（WS `query` 直接返回 `result` 字段的值）。
fn parse_statements_value(value: Json) -> Vec<StmtResult> {
    let items = match value {
        Json::Array(items) => items,
        other => vec![other],
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let status = item.get("status").and_then(Json::as_str).unwrap_or("OK");
        let result = item.get("result").cloned().unwrap_or(Json::Null);
        let ok = status.eq_ignore_ascii_case("OK");
        let error = if ok {
            None
        } else {
            Some(match &result {
                Json::String(s) => s.clone(),
                other => other.to_string(),
            })
        };
        out.push(StmtResult { ok, result, error });
    }
    out
}

/// 取一片响应文本用于错误提示（截断，不整段倾倒）。
fn snippet(text: &str) -> String {
    text.chars().take(200).collect()
}

/// 解析连接串（与 XCode 键名兼容）。
///
/// 示例：`Server=127.0.0.1;Port=8000;Namespace=test;Database=test;Uid=root;Pwd=root;Provider=SurrealDB`
fn parse_settings(cs: &ConnectionString) -> Result<SurrealSettings> {
    let server = cs
        .get("server")
        .or(cs.get("host"))
        .or(cs.get("data source"))
        .unwrap_or("127.0.0.1")
        .trim()
        .to_string();
    let database = cs
        .get("database")
        .or(cs.get("db"))
        .or(cs.get("initial catalog"))
        .unwrap_or("test")
        .trim()
        .to_string();
    // 命名空间缺省跟随数据库名（SurrealDB 的 ns 与 db 通常同名起步）
    let namespace = cs
        .get("namespace")
        .or(cs.get("ns"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&database)
        .to_string();
    let user = cs
        .get("uid")
        .or(cs.get("user"))
        .or(cs.get("username"))
        .unwrap_or("root")
        .to_string();
    let password = cs
        .get("pwd")
        .or(cs.get("password"))
        .or(cs.get("passwd"))
        .unwrap_or("root")
        .to_string();
    let timeout = match cs.get("timeout") {
        Some(v) => Duration::from_secs(
            v.parse::<u64>()
                .map_err(|e| Error::Model(format!("无效的 Timeout \"{v}\"：{e}")))?,
        ),
        None => Duration::from_secs(30),
    };
    // Server 已带协议前缀时直接用（允许 https 反向代理）；否则按 http + Port 拼
    let base_url = if server.starts_with("http://") || server.starts_with("https://") {
        server.trim_end_matches('/').to_string()
    } else {
        let port = cs
            .get("port")
            .map(|v| {
                v.parse::<u16>()
                    .map_err(|e| Error::Model(format!("无效的 Port \"{v}\"：{e}")))
            })
            .transpose()?
            .unwrap_or(8000);
        format!("http://{server}:{port}")
    };
    // WebSocket 目标：默认走 WS（性能最优）；`Transport=http` 或 https 地址强制只用 HTTP
    let transport = cs
        .get("transport")
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "ws".to_string());
    let ws_target = if transport == "http" {
        None
    } else {
        base_url.strip_prefix("http://").map(|rest| {
            let (host, port) = match rest.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), p.parse::<u16>().unwrap_or(80)),
                None => (rest.to_string(), 80),
            };
            (host, port)
        })
    };
    Ok(SurrealSettings {
        base_url,
        ws_target,
        namespace,
        database,
        user,
        password,
        timeout,
    })
}

/// JSON 值 → `DbValue`（数组/对象按紧凑 JSON 文本承载，向量列读回即 `[1,2,3,4]`）。
fn json_to_dbvalue(value: &Json) -> DbValue {
    match value {
        Json::Null => DbValue::Null,
        Json::Bool(v) => DbValue::Bool(*v),
        Json::Number(v) => {
            if let Some(i) = v.as_i64() {
                DbValue::Int(i)
            } else if let Some(f) = v.as_f64() {
                DbValue::Float(f)
            } else {
                DbValue::Text(v.to_string())
            }
        }
        Json::String(v) => DbValue::Text(v.clone()),
        Json::Array(_) | Json::Object(_) => DbValue::Text(value.to_string()),
    }
}

/// 把一条语句的结果（数组 / 对象 / 标量）转成 `RowSet`。
fn result_to_rowset(result: &Json) -> RowSet {
    let records: Vec<&Json> = match result {
        Json::Array(items) => items.iter().collect(),
        Json::Null => Vec::new(),
        other => vec![other],
    };

    // 列名：各行对象 key 的并集（按首次出现顺序）
    let mut columns: Vec<String> = Vec::new();
    for record in &records {
        if let Json::Object(map) = record {
            for key in map.keys() {
                if !columns.iter().any(|c| c == key) {
                    columns.push(key.clone());
                }
            }
        }
    }
    if columns.is_empty() && !records.is_empty() {
        columns.push("value".to_string());
    }

    let mut set = RowSet::new(columns.clone());
    for record in records {
        let mut values = Vec::with_capacity(columns.len());
        for column in &columns {
            let cell = match record {
                Json::Object(map) => map.get(column).map(json_to_dbvalue).unwrap_or(DbValue::Null),
                other => json_to_dbvalue(other),
            };
            values.push(cell);
        }
        set.push(values);
    }
    set
}

/// 取最后一条成功语句的结果；任一条失败即报错（带语句序号与错误消息）。
fn last_ok_result(results: &[StmtResult], context: &str) -> Result<Json> {
    for (index, item) in results.iter().enumerate() {
        if !item.ok {
            return Err(Error::Db(format!(
                "SurrealDB {context}失败（第 {} 条语句）：{}",
                index + 1,
                item.error.clone().unwrap_or_default()
            )));
        }
    }
    Ok(results
        .last()
        .map(|r| r.result.clone())
        .unwrap_or(Json::Null))
}

impl SqlSession for SurrealSession {
    fn kind(&self) -> DatabaseKind {
        DatabaseKind::SurrealDb
    }

    fn ping(&mut self) -> Result<()> {
        // `RETURN true` 不依赖任何表，一次 HTTP 往返即可判活
        let _ = self.query("RETURN true", &[])?;
        Ok(())
    }

    fn execute(&mut self, sql: &str, params: &[DbValue]) -> Result<u64> {
        let sql = inline_params(sql, params, LiteralStyle::Surreal)?;
        let results = self.run(&sql)?;
        let result = last_ok_result(&results, "执行")?;
        Ok(match result {
            Json::Array(items) => items.len() as u64,
            Json::Object(_) => 1,
            Json::Null => 0,
            _ => 1,
        })
    }

    fn query(&mut self, sql: &str, params: &[DbValue]) -> Result<RowSet> {
        let sql = inline_params(sql, params, LiteralStyle::Surreal)?;
        let results = self.run(&sql)?;
        let result = last_ok_result(&results, "查询")?;
        Ok(result_to_rowset(&result))
    }

    fn begin(&mut self) -> Result<()> {
        // WS 路径：真交互事务（`begin` → 后续请求带 `txn`）
        self.ws_control("begin")
    }

    fn commit(&mut self) -> Result<()> {
        self.ws_control("commit")
    }

    fn rollback(&mut self) -> Result<()> {
        self.ws_control("rollback")
    }

    /// 是否在显式事务中（HTTP 路径下 `begin` 是空操作，但标记仍会置位 → 并行批量写会放弃）。
    fn in_transaction(&self) -> bool {
        self.in_tx.load(Ordering::Acquire)
    }

    /// WS `insert` RPC 原生批量插入：该批值都能**无损**转 JSON 且 WS 可用时返回 `true`。
    ///
    /// 实测（SurrealDB 4.1.0-nightly，SCHEMAFULL 表）：
    /// - `int` / `string` / `bool` / `float` / `datetime`（ISO 串）/ `array<float,N>`（JSON 数组）/ `decimal`（JSON 数字，仅当 f64 无损）都接受；
    /// - **显式 `null` 会被拒**（`option<T>` 列写 `null` 报 `Couldn't coerce … found NULL`）→ `Null` 列**不写这个键**；
    /// - `bytes` 列拒 base64 串 → `Blob` 一律回退 SQL 文本。
    fn can_insert_rows_native(&self, columns: &[&str], rows: &[Vec<DbValue>]) -> bool {
        !columns.is_empty() && self.ws_enabled() && rows.iter().all(|row| row.iter().all(json_safe))
    }

    /// WS `insert [table, [{…}, …]]`（JSON 对象数组，跳过 SurrealQL 文本解析）。
    ///
    /// 实测写入吞吐（`bench_surreal_insert.py`，8000 行，debug 版服务端）：
    /// 文本 `INSERT … VALUES` ≈ 2000 行/秒；**RPC `insert` 批 2000 行 ≈ 8784 行/秒（4.4×）**。
    fn insert_rows_native(
        &mut self,
        table: &str,
        columns: &[&str],
        rows: &[Vec<DbValue>],
    ) -> Result<u64> {
        self.ensure_scope()?;
        let mut objects = Vec::with_capacity(rows.len());
        for row in rows {
            let mut map = serde_json::Map::new();
            for (index, column) in columns.iter().enumerate() {
                let value = row.get(index).unwrap_or(&DbValue::Null);
                // Null 不写键：SurrealDB 的 option<T> 列拒显式 null（实测）
                if value.is_null() {
                    continue;
                }
                map.insert((*column).to_string(), dbvalue_to_json(value));
            }
            objects.push(Json::Object(map));
        }
        let Some(outcome) = self.ws_rpc("insert", serde_json::json!([table, objects])) else {
            return Err(Error::Db(format!(
                "SurrealDB 原生批量插入需要 WebSocket /rpc 连接（表 {table}）"
            )));
        };
        let value = outcome?;
        Ok(value.as_array().map_or(0, |items| items.len() as u64))
    }

    fn last_identity(&mut self) -> Result<i64> {
        // SurrealDB 无「最近一次自增值」全局函数；自增列走 `insert_and_get_identity` 的回读路径
        Ok(0)
    }

    fn insert_and_get_identity(
        &mut self,
        sql: &str,
        params: &[DbValue],
        table: Option<&str>,
    ) -> Result<i64> {
        let _ = table;
        let sql = inline_params(sql, params, LiteralStyle::Surreal)?;
        let results = self.run(&sql)?;
        let result = last_ok_result(&results, "插入")?;
        let set = result_to_rowset(&result);
        let Some(row) = set.first() else {
            return Ok(0);
        };
        // 返回的记录里找自增列（模型里通常叫 `Id`；SurrealDB 的 record id 是 `id`，两者都在）
        for (name, value) in row.entries() {
            if name.eq_ignore_ascii_case("Id") {
                return Ok(value.as_i64().unwrap_or(0));
            }
        }
        Ok(0)
    }

    fn table_exists(&mut self, table: &str) -> Result<bool> {
        let results = self.run("INFO FOR DB")?;
        let result = last_ok_result(&results, "读取库信息")?;
        let tables = result.get("tables").and_then(Json::as_object);
        Ok(tables.is_some_and(|map| map.keys().any(|k| k.eq_ignore_ascii_case(table))))
    }

    fn table_columns(&mut self, table: &str) -> Result<Vec<String>> {
        let sql = format!("INFO FOR TABLE {}", quote_ident(table));
        let results = self.run(&sql)?;
        let result = last_ok_result(&results, "读取表信息")?;
        let mut columns: Vec<String> = Vec::new();
        if let Some(fields) = result.get("fields").and_then(Json::as_object) {
            for key in fields.keys() {
                // 只取顶层字段（嵌套字段在 INFO 里写作 `a.b`）
                if key.contains('.') {
                    continue;
                }
                columns.push(key.clone());
            }
        }
        Ok(columns)
    }
}

/// SurrealQL 标识符（反引号引用，内部反引号双写）。
fn quote_ident(ident: &str) -> String {
    format!("`{}`", ident.replace('`', "``"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_parsing_defaults_and_explicit() {
        let cs = ConnectionString::parse(
            "Server=127.0.0.1;Port=8000;Namespace=app;Database=main;Uid=root;Pwd=root;Provider=SurrealDB",
        );
        let s = parse_settings(&cs).unwrap();
        assert_eq!(s.base_url, "http://127.0.0.1:8000");
        assert_eq!(s.namespace, "app");
        assert_eq!(s.database, "main");
        assert_eq!(s.user, "root");
        assert_eq!(s.password, "root");

        // 命名空间缺省跟随数据库名；端口缺省 8000
        let cs2 = ConnectionString::parse("Server=db.local;Database=demo;Provider=surreal");
        let s2 = parse_settings(&cs2).unwrap();
        assert_eq!(s2.base_url, "http://db.local:8000");
        assert_eq!(s2.namespace, "demo");
        assert_eq!(s2.database, "demo");

        // Server 自带协议前缀（反代 https）时原样使用
        let cs3 = ConnectionString::parse(
            "Server=https://surreal.example.com/;Database=demo;Namespace=ns;Provider=SurrealDB",
        );
        let s3 = parse_settings(&cs3).unwrap();
        assert_eq!(s3.base_url, "https://surreal.example.com");
        assert_eq!(s3.namespace, "ns");
    }

    #[test]
    fn signin_bodies_cover_root_ns_db_scopes() {
        let cs = ConnectionString::parse(
            "Server=127.0.0.1;Port=8000;Namespace=app;Database=main;Uid=root;Pwd=root;Provider=SurrealDB",
        );
        let settings = parse_settings(&cs).unwrap();
        let bodies = signin_bodies(&settings);
        assert_eq!(bodies.len(), 3);
        // root 级：绝不能带 ns/db（带了服务端会按下一级校验而失败）
        let root: Json = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(root["user"], Json::String("root".into()));
        assert!(root.get("ns").is_none() && root.get("db").is_none());
        let ns: Json = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(ns["ns"], Json::String("app".into()));
        assert!(ns.get("db").is_none());
        let db: Json = serde_json::from_str(&bodies[2]).unwrap();
        assert_eq!(db["ns"], Json::String("app".into()));
        assert_eq!(db["db"], Json::String("main".into()));
    }

    #[test]
    fn json_safe_rejects_blob_and_lossy_decimal() {
        assert!(json_safe(&DbValue::Null));
        assert!(json_safe(&DbValue::Int(7)));
        assert!(json_safe(&DbValue::Text("x".into())));
        // 0.10 与 0.1 数值相等 → f64 往返无损
        assert!(json_safe(&DbValue::Decimal("0.10".parse().unwrap())));
        assert!(json_safe(&DbValue::Decimal("12.5".parse().unwrap())));
        // 18,4 精度：超过 f64 有效位数 → 不可无损 → 回退 SQL 文本
        assert!(!json_safe(&DbValue::Decimal("12345678901234.5678".parse().unwrap())));
        // bytes 列实测拒 base64 串 → Blob 不走原生
        assert!(!json_safe(&DbValue::Blob(vec![1, 2, 3])));
    }

    #[test]
    fn dbvalue_to_json_maps_vector_text_and_datetime() {
        // 向量列存成文本 `[1, 0, 0, 0]` → 展开成 JSON 数组（否则 array<float,N> 列被拒）
        let vector = dbvalue_to_json(&DbValue::Text("[1, 0, 0, 0]".into()));
        assert_eq!(vector, serde_json::json!([1, 0, 0, 0]));
        // 普通文本（含中括号但不是纯数字数组）保持字符串
        let plain = dbvalue_to_json(&DbValue::Text("[a, b]".into()));
        assert_eq!(plain, Json::String("[a, b]".into()));
        // 时间 → ISO 8601 串（实测可被 SurrealDB 的 datetime 列接受）
        let when = chrono::NaiveDate::from_ymd_opt(2026, 12, 31)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let json = dbvalue_to_json(&DbValue::DateTime(when));
        let text = json.as_str().unwrap_or_default();
        assert!(text.starts_with("2026-12-31T10:00:00"), "{text}");
        assert!(text.ends_with('Z'), "{text}");
    }

    #[test]
    fn parse_signin_token_reads_jwt_and_refresh_pair() {
        assert_eq!(
            parse_signin_token("\"eyJhbGciOi.payload.sig\"").as_deref(),
            Some("eyJhbGciOi.payload.sig")
        );
        // 实测（4.1.0-nightly）`POST /signin` 的真实响应形状
        assert_eq!(
            parse_signin_token(
                r#"{"code":200,"details":"Authentication succeeded","token":"e.y.J"}"#
            )
            .as_deref(),
            Some("e.y.J")
        );
        assert_eq!(
            parse_signin_token(r#"{"access":"a.b.c","refresh":"d.e.f"}"#).as_deref(),
            Some("a.b.c")
        );
        assert_eq!(parse_signin_token("\"\""), None);
        assert_eq!(parse_signin_token("not json"), None);
        assert_eq!(parse_signin_token(r#"{"refresh":"x"}"#), None);
    }

    #[test]
    fn parse_statements_reads_ok_and_err_items() {
        let text = r#"[{"status":"OK","time":"1.2ms","result":[{"id":"t:1","Id":1,"Name":"a"}]},
                        {"status":"ERR","time":"0.1ms","result":"Parse error: boom"}]"#;
        let items = parse_statements(text).unwrap();
        assert_eq!(items.len(), 2);
        assert!(items[0].ok);
        assert_eq!(items[0].result[0]["Name"], Json::String("a".into()));
        assert!(!items[1].ok);
        assert_eq!(items[1].error.as_deref(), Some("Parse error: boom"));
    }

    #[test]
    fn result_to_rowset_unions_object_keys() {
        let result: Json = serde_json::from_str(
            r#"[{"id":"t:1","Id":1,"Name":"a"},{"id":"t:2","Id":2,"Extra":true}]"#,
        )
        .unwrap();
        let set = result_to_rowset(&result);
        let columns: Vec<&str> = set.columns.iter().map(String::as_str).collect();
        assert_eq!(columns, vec!["id", "Id", "Name", "Extra"]);
        assert_eq!(set.len(), 2);
        assert_eq!(set.rows[1].get_by_name("Extra"), Some(&DbValue::Bool(true)));
        // 缺列按 Null 补齐
        assert_eq!(set.rows[1].get_by_name("Name"), Some(&DbValue::Null));
    }

    #[test]
    fn json_values_convert_like_other_drivers() {
        let result: Json = serde_json::from_str(
            r#"[{"i":7,"f":1.5,"s":"x","b":true,"n":null,"arr":[1,2,3],"obj":{"k":1}}]"#,
        )
        .unwrap();
        let set = result_to_rowset(&result);
        let row = set.first().unwrap();
        assert_eq!(row.get_by_name("i"), Some(&DbValue::Int(7)));
        assert_eq!(row.get_by_name("f"), Some(&DbValue::Float(1.5)));
        assert_eq!(row.get_by_name("s"), Some(&DbValue::Text("x".into())));
        assert_eq!(row.get_by_name("b"), Some(&DbValue::Bool(true)));
        assert_eq!(row.get_by_name("n"), Some(&DbValue::Null));
        // 向量列（SurrealDB `array<float>`）读回是紧凑文本 `[1,2,3]`
        assert_eq!(
            row.get_by_name("arr"),
            Some(&DbValue::Text("[1,2,3]".into()))
        );
    }
}
