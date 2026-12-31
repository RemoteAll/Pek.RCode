//! SurrealDB **WebSocket `/rpc`** 传输（性能最优路径，官方 SDK 的默认引擎）。
//!
//! 帧层/握手一律复用公共库 [`dhrust::net::ws_sync`]（2026-12-31 下沉），本模块只留
//! **SurrealDB RPC 语义**这一层薄壳：请求 id 配对、`error` → 错误、`begin/commit/cancel` 事务。
//!
//! 为什么不用 HTTP `/sql`：本机实测（SurrealDB 4.1.0-nightly，127.0.0.1:47800，
//! `RETURN 1` 单语句、N=60，脚本 `bench_surreal_transport.py`）：
//!
//! | 方式 | 平均 | p50 | p95 |
//! |---|---:|---:|---:|
//! | HTTP `/sql` + Basic（每请求新建连接） | 23.118 ms | 21.937 | 32.454 |
//! | HTTP `/sql` + Basic（keep-alive） | 20.753 ms | 20.665 | 22.303 |
//! | HTTP `/sql` + Bearer（keep-alive） | 1.962 ms | 1.794 | 2.663 |
//! | **WebSocket `/rpc` + 连接级 signin** | **1.463 ms** | **1.386** | **1.973** |
//!
//! ① Basic 鉴权每请求跑一次 argon2（`surrealdb/core/src/iam/verify.rs` 的 `verify_pass`，
//! m=19 MiB / t=2）占了 90% 时间，换 Bearer 即 11.8×；② 再换 WebSocket 会话（无每请求 HTTP
//! 头解析 + 连接级鉴权 + 单帧 128 MiB）再快 ~25%（15.8×）。
//!
//! WS 独有能力（HTTP `/sql` 做不到）：`begin/commit/cancel` 交互事务（本模块支持）、
//! 128 MiB 报文、`query_stream` 流式、`attach` 多会话（后两者未实现，驱动是同步阻塞模型）。
//! 负载用 JSON（`Sec-WebSocket-Protocol: json`）；CBOR / shaped 更省字节，但本机小包场景
//! 相对 JSON 的收益远小于上面两项，暂不做。

use std::time::Duration;

use dhrust::net::ws_sync::{WsConn, WsError};
use serde_json::Value as Json;

use crate::error::Error;

/// 连接级失败（可重连重试）与服务端业务失败（不可重试）的区分。
#[derive(Debug)]
pub enum WsFail {
    /// 传输层断开 / 超时 / 握手失败 → 值得重连后重试一次
    Connection(String),
    /// 服务端返回了 RPC `error` 对象（语法错误、权限、参数错等）
    Server(Error),
}

impl WsFail {
    /// 转成对外错误（带上下文，便于定位是哪一侧、哪一步出的问题）。
    pub fn into_error(self, context: &str) -> Error {
        match self {
            WsFail::Connection(msg) => Error::Db(format!("SurrealDB WebSocket {context}：{msg}")),
            WsFail::Server(err) => err,
        }
    }
}

impl From<WsError> for WsFail {
    fn from(err: WsError) -> Self {
        WsFail::Connection(err.to_string())
    }
}

/// SurrealDB RPC 连接（同步阻塞；一问一答，请求 id 递增）。
pub struct WsClient {
    /// 公共库的同步 WebSocket 连接（握手 + 帧层）
    conn: WsConn,
    /// 请求 id 计数器
    next_id: u64,
    /// 交互事务号（`begin` 返回的 UUID）；`Some` 时数据类请求都带 `txn` 字段
    txn: Option<String>,
}

/// 一次 RPC 请求会带 `txn` 的数据方法（`begin/commit/cancel` 自己不能带）。
const TXN_METHODS: [&str; 9] = [
    "query", "insert", "create", "update", "upsert", "delete", "select", "merge", "patch",
];

impl WsClient {
    /// 建立连接并完成连接级鉴权（`signin` → `use ns db`）。
    #[allow(clippy::too_many_arguments)]
    pub fn connect(
        host: &str,
        port: u16,
        namespace: &str,
        database: &str,
        user: &str,
        password: &str,
        timeout: Duration,
    ) -> std::result::Result<Self, WsFail> {
        // 自定义头把 ns/db 随升级请求带上（SurrealDB 按头选定会话的 ns/db）
        let conn = WsConn::connect(
            host,
            port,
            "/rpc",
            &["json"],
            &[("surreal-ns", namespace), ("surreal-db", database)],
            timeout,
        )?;
        let mut client = Self {
            conn,
            next_id: 0,
            txn: None,
        };
        // 连接级鉴权：整个连接只做一次（HTTP `/sql` 是每个请求都做一次 argon2）
        let token = client.call("signin", serde_json::json!([{ "user": user, "pass": password }]))?;
        if !token.is_string() {
            return Err(WsFail::Connection(format!(
                "WebSocket signin 响应异常：{}",
                snippet(&token.to_string())
            )));
        }
        // 选定命名空间 / 数据库（root 令牌本身不带 ns/db）
        client.call("use", serde_json::json!([namespace, database]))?;
        Ok(client)
    }

    /// 发一次 RPC 调用（如 `query`），返回值是响应里的 `result`。
    pub fn call(&mut self, method: &str, params: Json) -> std::result::Result<Json, WsFail> {
        self.next_id += 1;
        let id = self.next_id;
        let mut body = serde_json::Map::new();
        body.insert("id".into(), Json::from(id));
        body.insert("method".into(), Json::from(method));
        body.insert("params".into(), params);
        if TXN_METHODS.contains(&method) {
            if let Some(txn) = &self.txn {
                body.insert("txn".into(), Json::from(txn.clone()));
            }
        }
        self.conn.send_text(&Json::Object(body).to_string())?;

        // 服务端可能夹带通知帧（live query 等，无 id / id 不匹配）→ 跳过
        loop {
            let message = self.conn.recv_text()?;
            let value: Json = serde_json::from_str(&message).map_err(|e| {
                WsFail::Connection(format!(
                    "RPC 响应不是合法 JSON：{e}；片段：{}",
                    snippet(&message)
                ))
            })?;
            match value.get("id").and_then(Json::as_u64) {
                Some(rid) if rid == id => {}
                _ => continue,
            }
            if let Some(err) = value.get("error") {
                let message = err
                    .get("message")
                    .and_then(Json::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| err.to_string());
                return Err(WsFail::Server(Error::Db(format!(
                    "SurrealDB RPC {method} 失败：{message}"
                ))));
            }
            return Ok(value.get("result").cloned().unwrap_or(Json::Null));
        }
    }

    /// 开交互事务（`begin` → 记录 txn 号，后续数据请求自动带 `txn`）。
    pub fn begin(&mut self) -> std::result::Result<(), WsFail> {
        let txn = self.call("begin", Json::Array(Vec::new()))?;
        let Some(text) = txn.as_str() else {
            return Err(WsFail::Connection(format!(
                "begin 响应异常：{}",
                snippet(&txn.to_string())
            )));
        };
        self.txn = Some(text.to_string());
        Ok(())
    }

    /// 提交当前事务。
    pub fn commit(&mut self) -> std::result::Result<(), WsFail> {
        let Some(txn) = self.txn.take() else {
            return Ok(());
        };
        self.call("commit", serde_json::json!([txn])).map(|_| ())
    }

    /// 回滚（丢弃）当前事务。
    pub fn rollback(&mut self) -> std::result::Result<(), WsFail> {
        let Some(txn) = self.txn.take() else {
            return Ok(());
        };
        self.call("cancel", serde_json::json!([txn])).map(|_| ())
    }

    /// 当前是否处在事务中。
    pub fn in_txn(&self) -> bool {
        self.txn.is_some()
    }
}

/// 截断文本用于错误提示。
fn snippet(text: &str) -> String {
    text.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_fail_message_carries_context() {
        let err = WsFail::Connection("对端关闭连接".into()).into_error("查询");
        let text = err.to_string();
        assert!(text.contains("WebSocket 查询"), "{text}");
        assert!(text.contains("对端关闭连接"), "{text}");
    }

    #[test]
    fn txn_methods_exclude_transaction_control() {
        assert!(TXN_METHODS.contains(&"query"));
        assert!(!TXN_METHODS.contains(&"begin"));
        assert!(!TXN_METHODS.contains(&"commit"));
        assert!(!TXN_METHODS.contains(&"cancel"));
    }

    #[test]
    fn ws_error_converts_to_connection_failure() {
        let fail: WsFail = WsError::Closed("done".into()).into();
        assert!(matches!(fail, WsFail::Connection(msg) if msg.contains("done")));
    }
}
