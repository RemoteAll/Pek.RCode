//! HTTP/REST 型数据库驱动公用工具（ClickHouse / TDengine / InfluxDB）。
//!
//! 这些数据库的 HTTP 接口不提供标准的绑定参数协议，因此统一采用
//! “参数内联为字面量”的方式：值全部来自 [`DbValue`]（非用户拼接的原始 SQL），
//! 并按各方言语义严格转义，避免注入。

use std::time::Duration;

use crate::error::{Error, Result};
use crate::value::{DbValue, format_datetime};

/// 字面量渲染风格（各库字符串转义规则不同）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiteralStyle {
    /// 标准 SQL：单引号内部双写 `''`；二进制 `X'..'`；布尔 1/0（ODBC/HANA 系）
    Standard,
    /// ClickHouse：反斜杠转义；二进制用 `unhex('..')`
    ClickHouse,
    /// TDengine：反斜杠转义（与 MySQL 类似）
    TDengine,
    /// InfluxQL / 行协议：单引号转义 `\'`；布尔用 `true/false`
    Influx,
    /// SurrealQL：字符串单引号反斜杠转义；布尔 `true/false`；浮点带 `f` 后缀；
    /// 小数 `type::decimal('…')`；时间 `type::datetime('…Z')`；二进制 `encoding::base64::decode('…')`
    Surreal,
}

/// 把 SQL 中的 `?` 占位符按顺序替换为字面量（跳过单引号字符串内部）。
pub fn inline_params(sql: &str, params: &[DbValue], style: LiteralStyle) -> Result<String> {
    let mut out = String::with_capacity(sql.len() + params.len() * 8);
    let mut in_string = false;
    let mut index = 0usize;

    for ch in sql.chars() {
        if ch == '\'' {
            in_string = !in_string;
            out.push(ch);
            continue;
        }
        if ch == '?' && !in_string {
            let value = params.get(index).ok_or_else(|| {
                Error::Db("参数数量少于占位符数量（HTTP 型驱动内联参数失败）".into())
            })?;
            out.push_str(&render_literal(value, style));
            index += 1;
            continue;
        }
        out.push(ch);
    }

    if index != params.len() {
        return Err(Error::Db(format!(
            "参数数量（{}）多于占位符数量（{index}）",
            params.len()
        )));
    }
    Ok(out)
}

/// `DbValue` → SQL 字面量。
pub fn render_literal(value: &DbValue, style: LiteralStyle) -> String {
    match value {
        DbValue::Null => "NULL".to_string(),
        DbValue::Bool(v) => match style {
            LiteralStyle::Influx | LiteralStyle::Surreal => {
                if *v {
                    "true".into()
                } else {
                    "false".into()
                }
            }
            _ => {
                if *v {
                    "1".into()
                } else {
                    "0".into()
                }
            }
        },
        DbValue::Int(v) => v.to_string(),
        DbValue::Float(v) => {
            if v.is_finite() {
                match style {
                    // SurrealQL 浮点字面量带 `f` 后缀（`1.0f`）：不带会被解成整数
                    LiteralStyle::Surreal => format!("{v:?}f"),
                    _ => v.to_string(),
                }
            } else {
                "NULL".into()
            }
        }
        DbValue::Decimal(v) => match style {
            // SurrealQL：`type::decimal('12.5')`（保证任意精度/标度都被精确解析）
            LiteralStyle::Surreal => format!("type::decimal('{v}')"),
            _ => v.to_string(),
        },
        DbValue::Text(v) => quote_string(v, style),
        DbValue::Blob(v) => match style {
            // ClickHouse：十六进制转字符串
            LiteralStyle::ClickHouse => format!("unhex('{}')", to_hex(v)),
            // 标准 SQL：十六进制二进制字面量
            LiteralStyle::Standard => format!("X'{}'", to_hex(v)),
            // SurrealQL：base64 解码成 bytes
            LiteralStyle::Surreal => {
                format!("encoding::base64::decode('{}')", base64_encode(v))
            }
            // TDengine/InfluxDB：二进制字面量不受支持，降级为十六进制文本
            _ => quote_string(&to_hex(v), style),
        },
        DbValue::DateTime(v) => match style {
            // SurrealQL 的 datetime 是 UTC：`type::datetime('2026-12-31T10:00:00.0000000Z')`
            LiteralStyle::Surreal => {
                let text = format_datetime(v).replacen(' ', "T", 1);
                format!("type::datetime('{text}Z')")
            }
            _ => quote_string(&format_datetime(v), style),
        },
    }
}

/// 字符串字面量转义。
pub fn quote_string(text: &str, style: LiteralStyle) -> String {
    match style {
        LiteralStyle::Standard => format!("'{}'", text.replace('\'', "''")),
        _ => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
    }
}

/// 十六进制编码。
pub fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// 构建带全局超时的 HTTP 客户端（错误体由调用方读取，便于得出可读错误信息）。
///
/// **按超时值分桶缓存复用**：`ureq::Agent` 内部持有连接池（HTTP keep-alive），每次调用新建
/// Agent 会退化成「每个请求重新 TCP（+ TLS）握手」，高并发 HTTP 型驱动（SurrealDB / ClickHouse /
/// TDengine / InfluxDB）下吞吐会明显下降。Agent 本身是 Arc 克隆（ureq 3.4 `#[derive(Clone)]`），
/// 取用几乎零成本。
fn agent(timeout: Duration) -> ureq::Agent {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Vec<(Duration, ureq::Agent)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, agent)) = guard.iter().find(|(t, _)| *t == timeout) {
        return agent.clone();
    }
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build();
    let agent = ureq::Agent::new_with_config(config);
    guard.push((timeout, agent.clone()));
    agent
}

/// 发送 HTTP 请求（POST 文本），返回响应体文本；非 2xx 时给出带响应体的错误。
pub fn post_text(
    url: &str,
    body: &str,
    auth: Option<(&str, &str)>,
    timeout: Duration,
) -> Result<String> {
    send_post(
        url,
        body,
        "text/plain; charset=utf-8",
        auth,
        None,
        timeout,
        None,
    )
}

/// 同 [`post_text`]，可携带 `User-Agent`（`None` = 不发送该头）。
pub fn post_text_ua(
    url: &str,
    body: &str,
    auth: Option<(&str, &str)>,
    timeout: Duration,
    user_agent: Option<&str>,
) -> Result<String> {
    send_post(
        url,
        body,
        "text/plain; charset=utf-8",
        auth,
        None,
        timeout,
        user_agent,
    )
}

/// 发送 HTTP 请求（POST JSON），返回响应体文本；非 2xx 时给出带响应体的错误。
pub fn post_json(
    url: &str,
    body: &str,
    auth: Option<(&str, &str)>,
    timeout: Duration,
) -> Result<String> {
    send_post(
        url,
        body,
        "application/json; charset=utf-8",
        auth,
        None,
        timeout,
        None,
    )
}

/// 同 [`post_json`]，可携带 `User-Agent`（`None` = 不发送该头）。
pub fn post_json_ua(
    url: &str,
    body: &str,
    auth: Option<(&str, &str)>,
    timeout: Duration,
    user_agent: Option<&str>,
) -> Result<String> {
    send_post(
        url,
        body,
        "application/json; charset=utf-8",
        auth,
        None,
        timeout,
        user_agent,
    )
}

/// 同 [`post_json`]，可携带 **Bearer 令牌**（代理按用户身份放行）与 `User-Agent`。
///
/// <param name="bearer">`Authorization: Bearer <令牌>`；`None` = 不发送</param>
pub fn post_json_auth(
    url: &str,
    body: &str,
    auth: Option<(&str, &str)>,
    bearer: Option<&str>,
    timeout: Duration,
    user_agent: Option<&str>,
) -> Result<String> {
    send_post(
        url,
        body,
        "application/json; charset=utf-8",
        auth,
        bearer,
        timeout,
        user_agent,
    )
}

/// 发送 HTTP 请求（POST JSON 体），返回响应体**原始字节**（用于二进制协议应答）。
///
/// <param name="accept_octet_stream">是否声明 `Accept: application/octet-stream`（C# DbServer 二进制应答）</param>
/// <returns>响应体字节</returns>
pub fn post_bytes(
    url: &str,
    body: &str,
    accept_octet_stream: bool,
    auth: Option<(&str, &str)>,
    timeout: Duration,
) -> Result<Vec<u8>> {
    post_bytes_auth(url, body, accept_octet_stream, auth, None, timeout, None)
}

/// 同 [`post_bytes`]，可携带 `User-Agent`（`None` = 不发送该头）。
pub fn post_bytes_ua(
    url: &str,
    body: &str,
    accept_octet_stream: bool,
    auth: Option<(&str, &str)>,
    timeout: Duration,
    user_agent: Option<&str>,
) -> Result<Vec<u8>> {
    post_bytes_auth(
        url,
        body,
        accept_octet_stream,
        auth,
        None,
        timeout,
        user_agent,
    )
}

/// 同 [`post_bytes`]，可携带 **Bearer 令牌**与 `User-Agent`。
pub fn post_bytes_auth(
    url: &str,
    body: &str,
    accept_octet_stream: bool,
    auth: Option<(&str, &str)>,
    bearer: Option<&str>,
    timeout: Duration,
    user_agent: Option<&str>,
) -> Result<Vec<u8>> {
    let agent = agent(timeout);
    let mut request = agent
        .post(url)
        .header("Content-Type", "application/json; charset=utf-8");
    if accept_octet_stream {
        request = request.header("Accept", "application/octet-stream");
    }
    if let Some(ua) = user_agent {
        request = request.header("User-Agent", ua);
    }
    if let Some(token) = bearer {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }

    if let Some((user, password)) = auth {
        let token = base64_encode(format!("{user}:{password}").as_bytes());
        request = request.header("Authorization", &format!("Basic {token}"));
    }

    let mut response = request
        .send(body)
        .map_err(|e| Error::Db(format!("HTTP 请求失败：{e}")))?;
    let status = response.status();
    let bytes = response
        .body_mut()
        .read_to_vec()
        .map_err(|e| Error::Db(format!("读取 HTTP 响应失败：{e}")))?;
    if !status.is_success() {
        let text = String::from_utf8_lossy(&bytes);
        return Err(Error::Db(format!(
            "HTTP {}：{}",
            status.as_u16(),
            text.trim()
        )));
    }
    Ok(bytes)
}

/// POST 请求的公共实现。
fn send_post(
    url: &str,
    body: &str,
    content_type: &str,
    auth: Option<(&str, &str)>,
    bearer: Option<&str>,
    timeout: Duration,
    user_agent: Option<&str>,
) -> Result<String> {
    let agent = agent(timeout);
    let mut request = agent.post(url).header("Content-Type", content_type);
    if let Some(ua) = user_agent {
        request = request.header("User-Agent", ua);
    }
    if let Some(token) = bearer {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }

    if let Some((user, password)) = auth {
        let token = base64_encode(format!("{user}:{password}").as_bytes());
        request = request.header("Authorization", &format!("Basic {token}"));
    }

    let mut response = request
        .send(body)
        .map_err(|e| Error::Db(format!("HTTP 请求失败：{e}")))?;
    let status = response.status();
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|e| Error::Db(format!("读取 HTTP 响应失败：{e}")))?;
    if !status.is_success() {
        return Err(Error::Db(format!(
            "HTTP {}：{}",
            status.as_u16(),
            text.trim()
        )));
    }
    Ok(text)
}

/// 发送 HTTP GET，返回响应体文本。
pub fn get_text(url: &str, auth: Option<(&str, &str)>, timeout: Duration) -> Result<String> {
    get_text_auth(url, auth, None, timeout, None)
}

/// 发送 HTTP POST 文本，并附带**自定义请求头**（SurrealDB 的 `surreal-ns` / `surreal-db`）。
pub fn post_text_headers(
    url: &str,
    body: &str,
    auth: Option<(&str, &str)>,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<String> {
    post_text_headers_bearer(url, body, auth, None, headers, timeout)
}

/// 同 [`post_text_headers`]，但可用 **Bearer 令牌**鉴权（`token` 为 `Some` 时只用令牌，
/// 不再发 Basic——`auth` 被忽略）。
///
/// SurrealDB 的 HTTP `/sql` 用 Basic 时**每个请求都要跑一次 argon2**
/// （`surrealdb/core/src/iam/verify.rs` 的 `verify_pass`，默认 m=19 MiB / t=2，且同步阻塞
/// 工作线程）；换成 `/signin` 换来的 JWT 后每请求只验签，高并发下这是最大的开销项。
pub fn post_text_headers_bearer(
    url: &str,
    body: &str,
    auth: Option<(&str, &str)>,
    token: Option<&str>,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<String> {
    let agent = agent(timeout);
    let mut request = agent
        .post(url)
        .header("Content-Type", "text/plain; charset=utf-8")
        .header("Accept", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if let Some(token) = token {
        request = request.header("Authorization", &format!("Bearer {token}"));
    } else if let Some((user, password)) = auth {
        let basic = base64_encode(format!("{user}:{password}").as_bytes());
        request = request.header("Authorization", &format!("Basic {basic}"));
    }
    let mut response = request
        .send(body)
        .map_err(|e| Error::Db(format!("HTTP 请求失败：{e}")))?;
    let status = response.status();
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|e| Error::Db(format!("读取 HTTP 响应失败：{e}")))?;
    if !status.is_success() {
        return Err(Error::Db(format!(
            "HTTP {}：{}",
            status.as_u16(),
            text.trim()
        )));
    }
    Ok(text)
}

/// 同 [`get_text`]，可携带 `User-Agent`（`None` = 不发送该头）。
pub fn get_text_ua(
    url: &str,
    auth: Option<(&str, &str)>,
    timeout: Duration,
    user_agent: Option<&str>,
) -> Result<String> {
    get_text_auth(url, auth, None, timeout, user_agent)
}

/// 同 [`get_text`]，可携带 **Bearer 令牌**与 `User-Agent`。
pub fn get_text_auth(
    url: &str,
    auth: Option<(&str, &str)>,
    bearer: Option<&str>,
    timeout: Duration,
    user_agent: Option<&str>,
) -> Result<String> {
    let bytes = get_bytes_auth(url, auth, bearer, timeout, user_agent)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// 发送 HTTP GET，返回响应体**原始字节**（下载升级包/图片等二进制内容）。
pub fn get_bytes(url: &str, auth: Option<(&str, &str)>, timeout: Duration) -> Result<Vec<u8>> {
    get_bytes_auth(url, auth, None, timeout, None)
}

/// 同 [`get_bytes`]，可携带 **Bearer 令牌**与 `User-Agent`。
pub fn get_bytes_auth(
    url: &str,
    auth: Option<(&str, &str)>,
    bearer: Option<&str>,
    timeout: Duration,
    user_agent: Option<&str>,
) -> Result<Vec<u8>> {
    let agent = agent(timeout);
    let mut request = agent.get(url);
    if let Some(ua) = user_agent {
        request = request.header("User-Agent", ua);
    }
    if let Some(token) = bearer {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }

    if let Some((user, password)) = auth {
        let token = base64_encode(format!("{user}:{password}").as_bytes());
        request = request.header("Authorization", &format!("Basic {token}"));
    }

    let mut response = request
        .call()
        .map_err(|e| Error::Db(format!("HTTP 请求失败：{e}")))?;
    let status = response.status();
    let bytes = response
        .body_mut()
        .read_to_vec()
        .map_err(|e| Error::Db(format!("读取 HTTP 响应失败：{e}")))?;
    if !status.is_success() {
        let text = String::from_utf8_lossy(&bytes);
        return Err(Error::Db(format!(
            "HTTP {}：{}",
            status.as_u16(),
            text.trim()
        )));
    }
    Ok(bytes)
}

/// Base64 编码（Basic 认证用）——实现已下沉 `dhrust::sign::base64_encode`（2026-10-09 收编；
/// 原"避免引入额外依赖"的内联实现不再需要——dhrust 本就是本仓依赖）。
fn base64_encode(input: &[u8]) -> String {
    dhrust::sign::base64_encode(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_params_skips_quoted_strings() {
        let sql = "INSERT INTO t (a, b) VALUES (?, 'x?y')";
        let out = inline_params(sql, &[DbValue::Int(1)], LiteralStyle::ClickHouse).unwrap();
        assert_eq!(out, "INSERT INTO t (a, b) VALUES (1, 'x?y')");
    }

    #[test]
    fn inline_params_count_mismatch() {
        assert!(inline_params("SELECT ?", &[], LiteralStyle::TDengine).is_err());
        assert!(inline_params("SELECT 1", &[DbValue::Int(1)], LiteralStyle::TDengine).is_err());
    }

    #[test]
    fn literal_rendering() {
        assert_eq!(
            render_literal(&DbValue::Null, LiteralStyle::ClickHouse),
            "NULL"
        );
        assert_eq!(
            render_literal(&DbValue::Bool(true), LiteralStyle::Influx),
            "true"
        );
        assert_eq!(
            render_literal(&DbValue::Bool(true), LiteralStyle::ClickHouse),
            "1"
        );
        assert_eq!(
            render_literal(&DbValue::Text("it's".into()), LiteralStyle::TDengine),
            "'it\\'s'"
        );
        assert_eq!(
            render_literal(&DbValue::Blob(vec![0x01, 0xab]), LiteralStyle::ClickHouse),
            "unhex('01ab')"
        );
    }

    #[test]
    fn base64_basic() {
        assert_eq!(base64_encode(b"root:taosdata"), "cm9vdDp0YW9zZGF0YQ==");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
    }
}
