//! MySQL 驱动：对应 DH.NCode 的 `MySql.cs`（基于 `mysql` crate，纯 Rust 协议实现）。
//!
//! 连接串与 XCode 完全兼容：
//!
//! ```text
//! Server=localhost;Port=3306;Database=mes;Uid=root;Pwd=***;provider=mysql;SslMode=None
//! ```
//!
//! 实现要点：
//! - 值转换按 MySQL 协议类型处理：`BIT(n)` 大端字节 → 整数；二进制列 → Blob；其余字节尝试 UTF-8 文本
//! - 时间使用原生 `DATE/DATETIME` 绑定与解析（含微秒），非法日期（如 `0000-00-00`）退化为文本不丢数据
//! - 表结构探测走 `information_schema`（与 XCode 反向工程一致）
//! - 自增回写：`SELECT LAST_INSERT_ID()`
//!
//! TLS 说明（缺省 tls-native 后端；`--no-default-features --features tls-rustls` 可换 rustls 后端）：
//! - `SslMode=None/Disabled`：明文连接
//! - `SslMode=Preferred`（缺省）：先尝试 TLS，服务器不支持时回退明文（对齐 MySqlConnector）
//! - `SslMode=Required`：强制 TLS，只加密不校验证书
//! - `SslMode=VerifyCA`：校验证书链、不校验主机名；`SslMode=VerifyFull`：全量校验
//! - 根证书可用 `SslCa`/`CertificateFile` 指定（PEM/DER）
//! - 客户端证书（`SslCert`/`SslKey`，PEM）需 rustls 后端：
//!   `--no-default-features --features tls-rustls`；缺省 native-tls 后端仅支持 PKCS#12，会返回明确错误

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Datelike, Timelike};
use mysql::consts::{ColumnFlags, ColumnType};
use mysql::prelude::Queryable;
use mysql::{Column, Conn, Opts, OptsBuilder, Value};

use crate::dal::ConnectionString;
use crate::dialect::DatabaseKind;
use crate::error::{Error, Result};
use crate::session::{RowSet, SqlSession};
use crate::value::DbValue;

/// 列名 + 列元信息的缓存条目（列名与元信息各自共享，命中时零分配克隆）。
type ColumnCacheEntry = (Arc<Vec<String>>, Arc<Vec<ValueMeta>>);

/// MySQL 会话。
pub struct MysqlSession {
    /// mysql crate 连接（同步、内部带缓冲）
    conn: Conn,
    /// 列名 + 列元信息缓存（SQL → 列信息；同构查询不再重建）
    column_cache: HashMap<String, ColumnCacheEntry>,
    /// 服务端表名是否**区分大小写**（`@@lower_case_table_names = 0`，Linux 默认）。
    ///
    /// `None` = 尚未探测；首次判表存在性时读一次并缓存（连接内存态，不占往返）。
    case_sensitive_tables: Option<bool>,
}

/// 列名缓存容量（SQL → 列信息）：超出后整表清空，动态 SQL 不会无界增长。
pub const COLUMN_CACHE_CAPACITY: usize = 128;

/// 预编译语句缓存默认容量（连接串 `StatementCacheSize=` 可覆盖）。
///
/// 物联网场景常见「几十张表 × 插入/查询/更新/删除」= 上百条同构 SQL，
/// 缓存它们可避免 LRU 淘汰后反复 prepare（每次多一次往返）。
///
/// 为什么是 64（2026-12-24 从 256 收敛）：MySQL `max_prepared_stmt_count` 默认 16382，
/// 服务端语句配额按「连接数 × 每连接缓存」消耗；池上限 64 连接 × 64 条 = 4096，
/// 留 4 倍余量给多服务共用同一个 MySQL 实例（旧值 64×256=16384 恰好顶到上限，
/// 现场报 `ERROR 1461`）。
///
/// 默认 64 可覆盖；超出后 crate 按 LRU 淘汰（不影响正确性，仅多一次 prepare 往返）。
pub const DEFAULT_STMT_CACHE_SIZE: usize = 64;

impl MysqlSession {
    /// 根据 XCode 风格连接串打开连接。
    pub fn open(conn_str: &ConnectionString) -> Result<Self> {
        let settings = parse_settings(conn_str)?;
        let (conn, _used_tls) = connect_with_fallback(&settings)?;

        Ok(Self {
            conn,
            column_cache: HashMap::new(),
            case_sensitive_tables: None,
        })
    }

    /// 表名比对条件（见 [`table_name_match_condition`]）：服务器规则**探测一次后缓存**。
    ///
    /// 读不到 `@@lower_case_table_names` 时按「不区分大小写」处理 —— 与历史行为一致，
    /// 宁可漏建也不会把同名不同大小写的表重复建出来。
    fn table_name_match(&mut self) -> &'static str {
        let sensitive = match self.case_sensitive_tables {
            Some(v) => v,
            None => {
                let v: Option<i64> = self
                    .conn
                    .query_first("SELECT @@lower_case_table_names")
                    .ok()
                    .flatten();
                let sensitive = v == Some(0);
                self.case_sensitive_tables = Some(sensitive);
                sensitive
            }
        };
        table_name_match_condition(sensitive)
    }

    /// 执行查询并构建结果集（owned / borrowed 两条参数入口共用）。
    fn query_with_values(&mut self, sql: &str, values: Vec<Value>) -> Result<RowSet> {
        let Self {
            conn,
            column_cache,
            ..
        } = self;
        let result = conn.exec_iter(sql, values).map_err(map_err)?;

        // 列名 + 列元信息按 SQL 缓存：分页/条件只有参数不同的同构查询不再每轮重建
        // （宽表每轮省 N 次 String 分配 + 一次元信息 Vec）。
        let (columns, metas) = match column_cache.get(sql) {
            Some((columns, metas)) => (columns.clone(), metas.clone()),
            None => {
                let columns: Vec<String> = result
                    .columns()
                    .as_ref()
                    .iter()
                    .map(|c| c.name_str().to_string())
                    .collect();
                let metas: Vec<ValueMeta> = result
                    .columns()
                    .as_ref()
                    .iter()
                    .map(ValueMeta::of)
                    .collect();
                let entry = (Arc::new(columns), Arc::new(metas));
                if column_cache.len() >= COLUMN_CACHE_CAPACITY {
                    column_cache.clear();
                }
                column_cache.insert(sql.to_string(), entry.clone());
                entry
            }
        };

        let mut rows = RowSet::with_columns(columns);
        for row in result {
            let row = row.map_err(map_err)?;
            let values = row.unwrap();
            let mut line = Vec::with_capacity(values.len());
            for (index, value) in values.into_iter().enumerate() {
                let meta = metas.get(index);
                line.push(match meta {
                    Some(meta) => mysql_to_dbvalue(value, meta),
                    // 理论上不会发生（值数量与列数量一致）
                    None => mysql_to_dbvalue(
                        value,
                        &ValueMeta {
                            is_bit: false,
                            is_binary: false,
                            is_json: false,
                            is_vector: false,
                        },
                    ),
                });
            }
            rows.push(line);
        }

        Ok(rows)
    }
}

/// 安装 rustls 进程级默认 CryptoProvider（ring）。
///
/// `mysql` crate 的 `rustls` 特性内部用 `rustls::ClientConfig::builder()`（读进程默认提供者）。
/// 依赖图里同时编入 `ring` 与 `aws-lc-rs` 时 Rustls 无法自动选择（"Could not automatically
/// determine the process-level CryptoProvider"），TLS 首连会在驱动宿主线程 panic → 调用方看到
/// `HTTP 请求失败：io: Peer disconnected`。这里在真正建连前显式安装 ring（与 dhrust net-tls 同提供者）。
#[cfg(feature = "tls-rustls")]
fn ensure_rustls_provider() {
    use std::sync::Once;
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[cfg(not(feature = "tls-rustls"))]
fn ensure_rustls_provider() {}

/// 单次建连（按是否启用 TLS 组装选项）。
fn connect_once(settings: &MysqlSettings, tls: bool) -> std::result::Result<Conn, mysql::Error> {
    if tls {
        ensure_rustls_provider();
    }
    Conn::new(build_opts(settings, tls))
}

/// 本程序是否编译了 TLS 后端（`tls-native` / `tls-rustls` 任一）。
fn tls_available() -> bool {
    cfg!(any(feature = "tls-native", feature = "tls-rustls"))
}

/// 是否为认证类失败（1045 账号口令被拒 / 1130 主机不在允许列表）。
fn is_auth_error(err: &mysql::Error) -> bool {
    matches!(err, mysql::Error::MySqlError(e) if e.code == 1045 || e.code == 1130)
}

/// 按 `SslMode` 建连，并在**明文认证失败时用 TLS 再试一次**。
///
/// 为什么要有这次回退（实测踩到的现场）：同一台服务器、同一份连接串（`SslMode=None`），
/// C# / 面板走组件驱动的连接都正常，唯独内置驱动报 `ERROR 1045 ... (using password: YES)`。
/// 云数据库（阿里云 RDS 等）在 `caching_sha2_password` 下**非加密通道**要求走 RSA 全量认证，
/// 各家客户端实现差异很大；而多数 .NET 客户端默认会先协商 TLS，所以「别的客户端能连」。
///
/// 这里只在**首次失败且是认证类错误**时补救：成功则记一条告警日志（说明用了 TLS），
/// 失败则把两次错误一起给出，便于判断到底是口令、白名单还是 TLS 要求。
fn connect_with_fallback(settings: &MysqlSettings) -> Result<(Conn, bool)> {
    if settings.ssl_mode.is_some() && !tls_available() {
        dhrust::warn!(
            "[mysql] 连接串要求 SslMode={:?}，但本程序未编译 TLS 后端（tls-rustls / tls-native），\
             实际仍按明文连接；需要加密请重新编译并启用 TLS 特性",
            settings.ssl_mode
        );
    }

    let first = match settings.ssl_mode {
        None => connect_once(settings, false).map(|c| (c, false)),
        // Preferred：先尝试 TLS；服务器不支持 SSL 时回退明文（对齐 MySqlConnector 语义）
        Some(MysqlSslMode::Preferred) => match connect_once(settings, true) {
            Err(mysql::Error::DriverError(mysql::DriverError::TlsNotSupported)) => {
                connect_once(settings, false).map(|c| (c, false))
            }
            other => other.map(|c| (c, true)),
        },
        Some(_) => connect_once(settings, true).map(|c| (c, true)),
    };

    match first {
        Ok(value) => Ok(value),
        Err(err) => {
            // 只在「显式要求明文（SslMode=None）」且认证被拒时，才自动改走 TLS 再试
            if settings.ssl_mode.is_none() && tls_available() && is_auth_error(&err) {
                match connect_once(settings, true) {
                    Ok(conn) => {
                        dhrust::warn!(
                            "[mysql] {}:{} 明文认证被拒（{err}），已自动改用 TLS 连接成功；\
                             建议把连接串写成 SslMode=Preferred 固定该行为",
                            settings.host,
                            settings.port
                        );
                        return Ok((conn, true));
                    }
                    Err(tls_err) => return Err(wrap_error(settings, &err, Some(&tls_err))),
                }
            }
            Err(wrap_error(settings, &err, None))
        }
    }
}

/// 统一的连接失败文案：带上**实际送去认证的参数摘要**（口令只给长度，不落明文）。
///
/// 便于和 .NET / 组件驱动侧逐项对比：口令长度对不上 = 连接串里的口令被截断；
/// 完全一致仍 1045 = 账号来源 IP 未在白名单，或认证插件、SSL 要求不满足。
fn wrap_error(
    settings: &MysqlSettings,
    first: &mysql::Error,
    tls: Option<&mysql::Error>,
) -> Error {
    let base = format!(
        "连接 MySQL 失败（{}:{}，user={}，db={}，口令长度={}）：{first}",
        settings.host,
        settings.port,
        settings.user,
        settings.database.as_deref().unwrap_or("<未指定>"),
        settings.password.chars().count()
    );
    match tls {
        Some(err) => Error::Db(format!("{base}；已自动改用 TLS 重试，仍失败：{err}")),
        None => Error::Db(base),
    }
}

/// MySQL 的 TLS 模式（对齐 MySqlConnector 的 SslMode 语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MysqlSslMode {
    /// 能 TLS 就 TLS，服务器不支持时回退明文（缺省）
    Preferred,
    /// 强制 TLS，只加密不校验证书
    Required,
    /// 校验证书链、不校验主机名
    VerifyCa,
    /// 校验证书链与主机名
    VerifyFull,
}

/// 从连接串解析出的 MySQL 连接设置。
#[derive(Debug, Clone, PartialEq)]
struct MysqlSettings {
    /// 主机
    host: String,
    /// 端口（默认 3306）
    port: u16,
    /// 用户名（默认 root）
    user: String,
    /// 密码
    password: String,
    /// 数据库名（可空）
    database: Option<String>,
    /// 字符集（默认 utf8mb4，保证中文与 emoji 兼容）
    charset: String,
    /// 连接超时
    connect_timeout: Option<Duration>,
    /// 每次读超时（`ReadTimeout`，秒；`None` = 不设）
    read_timeout: Option<Duration>,
    /// 每次写超时（`WriteTimeout`，秒；`None` = 不设）
    write_timeout: Option<Duration>,
    /// TLS 模式（None 表示明文）
    ssl_mode: Option<MysqlSslMode>,
    /// 根证书路径（SslCa/CertificateFile，PEM/DER）
    ssl_root_cert: Option<String>,
    /// 预编译语句缓存容量（`StatementCacheSize`，默认 64）
    stmt_cache_size: usize,
    /// 会话初始化命令（`InitCommand`，分号分隔；在 `SET NAMES` 之后按序执行）
    init_commands: Vec<String>,
    /// 客户端证书链路径（PEM；仅 tls-rustls 后端，`SslCert`）
    #[cfg(feature = "tls-rustls")]
    ssl_client_cert: Option<String>,
    /// 客户端私钥路径（PEM；仅 tls-rustls 后端，`SslKey`）
    #[cfg(feature = "tls-rustls")]
    ssl_client_key: Option<String>,
}

/// 解析连接串为设置结构（与 XCode 的键名兼容）。
fn parse_settings(cs: &ConnectionString) -> Result<MysqlSettings> {
    // SslMode：与 MySqlConnector 语义对齐；缺省 Preferred（先试 TLS，服务器不支持回退明文）
    let ssl_mode = match cs.get("sslmode").map(|v| v.trim().to_ascii_lowercase()) {
        None => Some(MysqlSslMode::Preferred),
        Some(mode) => match mode.as_str() {
            "none" | "disabled" | "disable" | "off" => None,
            "preferred" | "prefer" => Some(MysqlSslMode::Preferred),
            "required" | "require" => Some(MysqlSslMode::Required),
            "verifyca" | "verify-ca" => Some(MysqlSslMode::VerifyCa),
            "verifyfull" | "verify-full" => Some(MysqlSslMode::VerifyFull),
            other => return Err(Error::Model(format!("无效的 SslMode \"{other}\""))),
        },
    };
    // 客户端证书：rustls 后端支持 PEM（SslCert/SslKey）；native-tls 仅 PKCS#12
    #[cfg(feature = "tls-rustls")]
    let (ssl_client_cert, ssl_client_key) = (
        cs.get("sslcert").map(str::to_string),
        cs.get("sslkey").map(str::to_string),
    );
    #[cfg(not(feature = "tls-rustls"))]
    if cs.get("sslcert").is_some() || cs.get("sslkey").is_some() {
        return Err(Error::Unsupported(
            "MySQL 客户端证书（SslCert/SslKey）需 rustls 后端：请用 --no-default-features --features tls-rustls 构建"
                .into(),
        ));
    }
    let ssl_root_cert = cs
        .get("sslca")
        .or(cs.get("certificatefile"))
        .map(str::to_string);

    let host = cs
        .get("server")
        .or(cs.get("host"))
        .or(cs.get("data source"))
        .unwrap_or("127.0.0.1")
        .to_string();

    let port = match cs.get("port") {
        Some(v) => v
            .parse::<u16>()
            .map_err(|e| Error::Model(format!("无效的 Port \"{v}\"：{e}")))?,
        None => 3306,
    };

    let user = cs
        .get("uid")
        .or(cs.get("user"))
        .or(cs.get("user id"))
        .or(cs.get("username"))
        .unwrap_or("root")
        .to_string();

    let password = cs
        .get("pwd")
        .or(cs.get("password"))
        .or(cs.get("passwd"))
        .unwrap_or("")
        .to_string();

    let database = cs
        .get("database")
        .or(cs.get("initial catalog"))
        .or(cs.get("db"))
        .map(str::to_string);

    let charset = cs
        .get("charset")
        .or(cs.get("characterset"))
        .unwrap_or("utf8mb4")
        .to_string();
    // 字符集名称将拼入初始化命令，需严格校验（防注入）
    if charset.is_empty()
        || !charset
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(Error::Model(format!("无效的字符集 \"{charset}\"")));
    }

    let connect_timeout = match cs.get("timeout").or(cs.get("connect timeout")) {
        Some(v) => {
            Some(Duration::from_secs(v.parse::<u64>().map_err(|e| {
                Error::Model(format!("无效的 Timeout \"{v}\"：{e}"))
            })?))
        }
        None => Some(Duration::from_secs(15)),
    };

    // 读写超时（秒；0 / 缺省 = 不设）：防网络黑洞/服务端僵死时连接无限期被占住（池子就会卡满）
    let parse_timeout = |key: &str, header: &str| -> Result<Option<Duration>> {
        match cs.get(key) {
            Some(v) => {
                let secs = v.trim().parse::<u64>().map_err(|e| {
                    Error::Model(format!("无效的 {header} \"{v}\"：{e}"))
                })?;
                Ok((secs > 0).then(|| Duration::from_secs(secs)))
            }
            None => Ok(None),
        }
    };
    let read_timeout = parse_timeout("readtimeout", "ReadTimeout")?;
    let write_timeout = parse_timeout("writetimeout", "WriteTimeout")?;

    // 预编译语句缓存容量（默认 64：池上限 64 × 64 = 4096，远离 max_prepared_stmt_count 16382）
    let stmt_cache_size = match cs.get("statementcachesize").or(cs.get("stmtcachesize")) {
        Some(v) => v
            .trim()
            .parse::<usize>()
            .map_err(|e| Error::Model(format!("无效的 StatementCacheSize \"{v}\"：{e}")))?,
        None => DEFAULT_STMT_CACHE_SIZE,
    };
    // 会话初始化命令（连接串 `InitCommand=`，分号分隔；用于 `SET SESSION ...` 级调优）
    let init_commands: Vec<String> = cs
        .get("initcommand")
        .map(|v| {
            v.split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    Ok(MysqlSettings {
        host,
        port,
        user,
        password,
        database,
        charset,
        connect_timeout,
        read_timeout,
        write_timeout,
        ssl_mode,
        ssl_root_cert,
        stmt_cache_size,
        init_commands,
        #[cfg(feature = "tls-rustls")]
        ssl_client_cert,
        #[cfg(feature = "tls-rustls")]
        ssl_client_key,
    })
}

/// 设置 → mysql crate 选项。
fn build_opts(settings: &MysqlSettings, tls: bool) -> Opts {
    let mut builder = OptsBuilder::new()
        .ip_or_hostname(Some(settings.host.clone()))
        .tcp_port(settings.port)
        .user(Some(settings.user.clone()))
        .pass(Some(settings.password.clone()));

    // v28 无 charset 选项：通过会话初始化命令设置（字符集已严格校验）
    // 连接串 `InitCommand=` 追加的会话级命令（如 `SET SESSION innodb_lock_wait_timeout=5`）在其后执行。
    let mut init: Vec<String> = Vec::with_capacity(1 + settings.init_commands.len());
    init.push(format!("SET NAMES {}", settings.charset));
    init.extend(settings.init_commands.iter().cloned());
    builder = builder.init(init);

    // 预编译语句缓存：`mysql` crate 的 `exec`/`exec_iter` 按 SQL 文本复用已编译语句；
    // ORM 生成的 SQL 高度同构（同表同列），容量过小会因 LRU 淘汰多出 prepare 往返（每个 ~1 RTT）。
    builder = builder.stmt_cache_size(settings.stmt_cache_size);

    if let Some(db) = &settings.database {
        builder = builder.db_name(Some(db.clone()));
    }
    if let Some(timeout) = settings.connect_timeout {
        builder = builder.tcp_connect_timeout(Some(timeout));
    }
    // 读写超时：不设时连接可能无限期挂住（网络黑洞化 / 服务端僵死），把池子名额占满
    builder = builder
        .read_timeout(settings.read_timeout)
        .write_timeout(settings.write_timeout);
    if tls {
        #[cfg(any(feature = "tls-native", feature = "tls-rustls"))]
        {
            builder = builder.ssl_opts(Some(build_ssl_opts(settings)));
        }
        #[cfg(not(any(feature = "tls-native", feature = "tls-rustls")))]
        {
            let _ = settings;
        }
    }

    Opts::from(builder)
}

/// 按 SslMode 组装 TLS 选项（校验开关对齐 MySqlConnector 语义）。
#[cfg(any(feature = "tls-native", feature = "tls-rustls"))]
fn build_ssl_opts(settings: &MysqlSettings) -> mysql::SslOpts {
    let mut ssl = mysql::SslOpts::default();
    match settings.ssl_mode {
        // Preferred/Required：只加密，不校验证书与主机名
        Some(MysqlSslMode::Preferred) | Some(MysqlSslMode::Required) => {
            ssl = ssl
                .with_danger_accept_invalid_certs(true)
                .with_danger_skip_domain_validation(true);
        }
        // VerifyCA：校验证书链、不校验主机名
        Some(MysqlSslMode::VerifyCa) => {
            ssl = ssl.with_danger_skip_domain_validation(true);
        }
        // VerifyFull：证书链与主机名全量校验
        Some(MysqlSslMode::VerifyFull) | None => {}
    }
    if let Some(path) = settings.ssl_root_cert.as_deref() {
        ssl = ssl.with_root_cert_path(Some(std::path::PathBuf::from(path)));
    }
    // 客户端证书（PEM；仅 rustls 后端可用）
    #[cfg(feature = "tls-rustls")]
    if let (Some(cert), Some(key)) = (
        settings.ssl_client_cert.as_deref(),
        settings.ssl_client_key.as_deref(),
    ) {
        ssl = ssl.with_client_identity(Some(mysql::ClientIdentity::new(
            std::path::PathBuf::from(cert),
            std::path::PathBuf::from(key),
        )));
    }
    ssl
}

/// `DbValue` → MySQL 参数值。
fn dbvalue_to_mysql(value: &DbValue) -> Value {
    match value {
        DbValue::Null => Value::NULL,
        DbValue::Bool(v) => Value::Int(i64::from(*v)),
        DbValue::Int(v) => Value::Int(*v),
        DbValue::Float(v) => Value::Double(*v),
        // DECIMAL 走文本传输（服务端解析，保持精度）
        DbValue::Decimal(v) => Value::Bytes(v.to_string().into_bytes()),
        DbValue::Text(v) => Value::Bytes(v.as_bytes().to_vec()),
        DbValue::Blob(v) => Value::Bytes(v.clone()),
        DbValue::DateTime(v) => Value::Date(
            v.year() as u16,
            v.month() as u8,
            v.day() as u8,
            v.hour() as u8,
            v.minute() as u8,
            v.second() as u8,
            v.and_utc().timestamp_subsec_micros(),
        ),
    }
}

/// `DbValue` → MySQL 参数值（**消耗**：文本/二进制直接移交内部缓冲，**零复制**）。
///
/// 这是 MySQL 驱动的关键优化：`mysql::Value::Bytes` 要求 owned `Vec<u8>`，
/// 借用版只能 `to_vec()` 复制；而 `String::into_bytes()` / 直接移交 `Vec<u8>` 是所有权移动，
/// 每次执行每列省一次分配 + 复制（ORM 写路径的参数用完即弃，正好走这条）。
fn dbvalue_to_mysql_owned(value: DbValue) -> Value {
    match value {
        DbValue::Null => Value::NULL,
        DbValue::Bool(v) => Value::Int(i64::from(v)),
        DbValue::Int(v) => Value::Int(v),
        DbValue::Float(v) => Value::Double(v),
        // DECIMAL 走文本传输（服务端解析，保持精度）
        DbValue::Decimal(v) => Value::Bytes(v.to_string().into_bytes()),
        DbValue::Text(v) => Value::Bytes(v.into_bytes()),
        DbValue::Blob(v) => Value::Bytes(v),
        DbValue::DateTime(v) => Value::Date(
            v.year() as u16,
            v.month() as u8,
            v.day() as u8,
            v.hour() as u8,
            v.minute() as u8,
            v.second() as u8,
            v.and_utc().timestamp_subsec_micros(),
        ),
    }
}

/// 列级元信息（读取转换用）。
#[derive(Debug, Clone, Copy)]
struct ValueMeta {
    /// 是否 BIT 类型（按大端字节解析为整数）
    is_bit: bool,
    /// 是否二进制列（按 Blob 处理而非文本）
    is_binary: bool,
    /// 是否 JSON 列（字符集是 binary，会带 `BINARY_FLAG`，但内容应还原为文本）
    is_json: bool,
    /// 是否向量列（wodenbase `VECTOR(n)`，MySQL 线类型 242）
    is_vector: bool,
}

impl ValueMeta {
    /// 从驱动列描述构造。
    fn of(column: &Column) -> Self {
        let is_json = column.column_type() == ColumnType::MYSQL_TYPE_JSON;
        let is_vector = column.column_type() == ColumnType::MYSQL_TYPE_VECTOR;
        Self {
            is_bit: column.column_type() == ColumnType::MYSQL_TYPE_BIT,
            // JSON/向量列字符集为 binary，带有 BINARY_FLAG；优先级低于 is_json / is_vector
            is_binary: !is_json && !is_vector && column.flags().contains(ColumnFlags::BINARY_FLAG),
            is_json,
            is_vector,
        }
    }
}

/// wodenbase 原生 `VECTOR` 线格式（小端 FLOAT32 坐标串）→ 文本 `[x,y,z]`。
///
/// 与 `vector_result_format=TEXT` 的文本形态一致（`1` 而不是 `1.0`，Rust Display 的 f32 即是如此）。
fn vector_bytes_to_text(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2 + 2);
    out.push('[');
    for (i, chunk) in bytes.chunks_exact(4).enumerate() {
        if i > 0 {
            out.push(',');
        }
        let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let _ = write!(out, "{v}");
    }
    out.push(']');
    out
}

/// MySQL 值 → `DbValue`。
fn mysql_to_dbvalue(value: Value, meta: &ValueMeta) -> DbValue {
    match value {
        Value::NULL => DbValue::Null,
        Value::Int(v) => DbValue::Int(v),
        Value::UInt(v) => DbValue::Int(v as i64),
        Value::Float(v) => DbValue::Float(f64::from(v)),
        Value::Double(v) => DbValue::Float(v),
        Value::Bytes(bytes) => {
            if meta.is_vector {
                // wodenbase 向量列：原生线格式是小端 FLOAT32 坐标串；
                // 若服务端按 `vector_result_format=TEXT` 返回文本（以 `[` 开头）则原样保留。
                if bytes.first() == Some(&b'[') {
                    match String::from_utf8(bytes) {
                        Ok(text) => DbValue::Text(text),
                        Err(e) => DbValue::Blob(e.into_bytes()),
                    }
                } else if !bytes.is_empty() && bytes.len() % 4 == 0 {
                    DbValue::Text(vector_bytes_to_text(&bytes))
                } else {
                    DbValue::Blob(bytes)
                }
            } else if meta.is_bit {
                // BIT(n) 按大端字节序列返回
                let mut acc: u64 = 0;
                for b in &bytes {
                    acc = (acc << 8) | u64::from(*b);
                }
                DbValue::Int(acc as i64)
            } else if meta.is_json || !meta.is_binary {
                // 文本列 + JSON 列：JSON 列的字符集是 binary（带 `BINARY_FLAG`），
                // 但内容是 JSON 原文，必须还原为文本（`DbValue::Text`）而非 Blob
                match String::from_utf8(bytes) {
                    Ok(text) => DbValue::Text(text),
                    Err(e) => DbValue::Blob(e.into_bytes()),
                }
            } else {
                DbValue::Blob(bytes)
            }
        }
        Value::Date(y, mo, d, h, mi, s, us) => {
            match chrono::NaiveDate::from_ymd_opt(y as i32, mo as u32, d as u32)
                .and_then(|date| date.and_hms_micro_opt(h as u32, mi as u32, s as u32, us))
            {
                Some(dt) => DbValue::DateTime(dt),
                // 非法日期（如 0000-00-00）退化为文本，保证不丢数据
                None => DbValue::Text(format!(
                    "{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{us:06}"
                )),
            }
        }
        Value::Time(neg, days, h, mi, s, us) => {
            // TIME 在本 ORM 数据类型中未单独建模：以文本保留原值
            let hours = u64::from(days) * 24 + u64::from(h);
            let sign = if neg { "-" } else { "" };
            DbValue::Text(format!("{sign}{hours:02}:{mi:02}:{s:02}.{us:06}"))
        }
    }
}

/// 驱动错误 → 统一错误。
///
/// **区分两类**（连接池的坏连接判定依赖它，见 `pool::is_connection_level_error`）：
/// - 业务 / 语句级错误（`MySqlError` 且不是连接类，如 1062 重复键、1461 预处理语句满）：
///   只是本次语句失败，连接协议状态仍然健康 → `MySQL 错误：…`，归还后继续复用；
/// - 连接级错误（IO / 驱动超时 / 协议失步 / 服务端 SQLSTATE class `08` 或连接类错误码，
///   如 1040 Too many connections、1053 Server shutdown、1152/1158/1159 Aborted connection）：
///   连接可能不干净或已断 → `MySQL 连接异常：…`，归还时据此关闭连接。
///
/// 2026-12-24 背景：旧实现不分类型，现场 1461（`max_prepared_stmt_count` 打满）时
/// 每条出错连接被判坏丢弃 → 重开新连接重新 prepare → 继续撞 1461，形成连接风暴。
fn map_err(e: mysql::Error) -> Error {
    if is_connection_error(&e) {
        Error::Db(format!("MySQL 连接异常：{e}"))
    } else {
        Error::Db(format!("MySQL 错误：{e}"))
    }
}

/// 该驱动错误是否属于「连接级」（连接可能已断或协议状态不干净 → 归还时必须关闭）。
///
/// 判定口径（基于类型而不是文本猜）：
/// - `MySqlError`：SQLSTATE 以 `08` 开头（连接异常类），或错误码 1040（Too many connections）、
///   1053（Server shutdown in progress）、1152 / 1158 / 1159（Aborted connection）、
///   1927（Connection was killed）→ 连接级；其余（1062、1146、1461、1615 等）只算语句级；
/// - `DriverError` 中的参数绑定类错误（`Params` / `MismatchedStmtParams` / `MixedParams` /
///   `BulkExecute`）属于调用方传参问题，协议仍完好 → 不算连接级；
/// - 其余（`IoError`、`CodecError`、超时、`PacketOutOfSync`、`UnexpectedPacket`、连接失败等）
///   → 连接级。
fn is_connection_error(e: &mysql::Error) -> bool {
    match e {
        mysql::Error::MySqlError(m) => {
            m.state.starts_with("08")
                || matches!(m.code, 1040 | 1053 | 1152 | 1158 | 1159 | 1927)
        }
        mysql::Error::DriverError(
            mysql::DriverError::Params(_)
            | mysql::DriverError::MismatchedStmtParams(..)
            | mysql::DriverError::MixedParams
            | mysql::DriverError::BulkExecute(_),
        ) => false,
        _ => true,
    }
}

impl SqlSession for MysqlSession {
    fn kind(&self) -> DatabaseKind {
        DatabaseKind::MySql
    }

    /// 协议层存活校验：`COM_PING`（一次往返，不消耗预处理语句配额）。
    fn ping(&mut self) -> Result<()> {
        self.conn.ping().map_err(map_err)
    }

    fn execute(&mut self, sql: &str, params: &[DbValue]) -> Result<u64> {
        let values: Vec<Value> = params.iter().map(dbvalue_to_mysql).collect();
        self.conn.exec_drop(sql, values).map_err(map_err)?;
        Ok(self.conn.affected_rows())
    }

    fn execute_owned(&mut self, sql: &str, params: Vec<DbValue>) -> Result<u64> {
        // 所有权移交：`Text(String)` / `Blob(Vec<u8>)` 直接移交内部缓冲（零复制）
        let values: Vec<Value> = params.into_iter().map(dbvalue_to_mysql_owned).collect();
        self.conn.exec_drop(sql, values).map_err(map_err)?;
        Ok(self.conn.affected_rows())
    }

    /// 执行 DDL：走**文本协议**（`query_drop`）。
    ///
    /// DDL 不需要参数绑定，文本来回更省一次 prepare；同时避开
    /// 「同一会话读过 `information_schema` 后再建函数/多值索引会误报 `ERROR 3107`」的问题
    /// （该类误报的绕过在 `Dal::exec_ddl` 里用新连接重试）。
    fn execute_ddl(&mut self, sql: &str) -> Result<u64> {
        self.conn.query_drop(sql).map_err(map_err)?;
        Ok(self.conn.affected_rows())
    }

    fn insert_and_get_identity_owned(
        &mut self,
        sql: &str,
        params: Vec<DbValue>,
        _table: Option<&str>,
    ) -> Result<i64> {
        let values: Vec<Value> = params.into_iter().map(dbvalue_to_mysql_owned).collect();
        self.conn.exec_drop(sql, values).map_err(map_err)?;
        // 驱动 OK 包已带自增主键：无需额外往返
        Ok(self.conn.last_insert_id() as i64)
    }

    fn query(&mut self, sql: &str, params: &[DbValue]) -> Result<RowSet> {
        let values: Vec<Value> = params.iter().map(dbvalue_to_mysql).collect();
        self.query_with_values(sql, values)
    }

    fn query_owned(&mut self, sql: &str, params: Vec<DbValue>) -> Result<RowSet> {
        let values: Vec<Value> = params.into_iter().map(dbvalue_to_mysql_owned).collect();
        self.query_with_values(sql, values)
    }

    fn begin(&mut self) -> Result<()> {
        self.conn.query_drop("START TRANSACTION").map_err(map_err)?;
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        self.conn.query_drop("COMMIT").map_err(map_err)?;
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        self.conn.query_drop("ROLLBACK").map_err(map_err)?;
        Ok(())
    }

    fn last_identity(&mut self) -> Result<i64> {
        let value: Option<i64> = self
            .conn
            .query_first("SELECT LAST_INSERT_ID()")
            .map_err(map_err)?;
        Ok(value.unwrap_or(0))
    }

    /// 插入并返回自增主键：读驱动 OK 包中的 `last_insert_id`，**省掉一次 `SELECT LAST_INSERT_ID()` 往返**。
    ///
    /// 通用 [`SqlSession::last_identity`] 仍走查询（中间可能夹其它语句，语义更稳）；
    /// 本方法只用于"插入后立即取主键"（`TableRef::insert`），两者等价。
    fn insert_and_get_identity(
        &mut self,
        sql: &str,
        params: &[DbValue],
        _table: Option<&str>,
    ) -> Result<i64> {
        let values: Vec<Value> = params.iter().map(dbvalue_to_mysql).collect();
        self.conn.exec_drop(sql, values).map_err(map_err)?;
        Ok(self.conn.last_insert_id() as i64)
    }

    fn table_exists(&mut self, table: &str) -> Result<bool> {
        let cond = self.table_name_match();
        let count: Option<i64> = self
            .conn
            .exec_first(
                &format!(
                    "SELECT COUNT(*) FROM information_schema.tables \
                     WHERE table_schema = DATABASE() AND {cond}"
                ),
                (table,),
            )
            .map_err(map_err)?;
        Ok(count.unwrap_or(0) > 0)
    }

    fn table_columns(&mut self, table: &str) -> Result<Vec<String>> {
        let cond = self.table_name_match();
        let names: Vec<String> = self
            .conn
            .exec(
                &format!(
                    "SELECT column_name FROM information_schema.columns \
                     WHERE table_schema = DATABASE() AND {cond} \
                     ORDER BY ordinal_position"
                ),
                (table,),
            )
            .map_err(map_err)?;
        Ok(names)
    }
}

/// 表名比对条件（**按服务器规则**）：
///
/// - `@@lower_case_table_names = 0`（Linux 默认，区分大小写）→ `BINARY table_name = ?`；
/// - 其它（Windows/macOS，库端把名字折成小写或比较时忽略大小写）→ `LOWER(...) = LOWER(?)`。
///
/// 为什么必须区分：MySQL 在区分大小写的服务器上 `Area` 与 `area` 是**两张不同的表**。
/// 若判存在性时永远忽略大小写，模型写 `area`、库里只有 C# 建的 `Area` 时会被误判成
/// 「已存在」→ `sync_schema` 直接跳过建表（也没有任何告警），随后按模型名查询就报
/// `ERROR 1146 Table '…area' doesn't exist`（2026-12-04 现场，账号明明有 CREATE 权限）。
fn table_name_match_condition(case_sensitive: bool) -> &'static str {
    if case_sensitive {
        "BINARY table_name = ?"
    } else {
        "LOWER(table_name) = LOWER(?)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_from_xcode_connection_string() {
        let cs = ConnectionString::parse(
            "Server=10.0.0.8;Port=3307;Database=mes;Uid=sa;Pwd=p@ss;provider=mysql;SslMode=None",
        );
        let s = parse_settings(&cs).unwrap();
        assert_eq!(s.host, "10.0.0.8");
        assert_eq!(s.port, 3307);
        assert_eq!(s.user, "sa");
        assert_eq!(s.password, "p@ss");
        assert_eq!(s.database.as_deref(), Some("mes"));
        assert_eq!(s.charset, "utf8mb4");
        assert!(s.connect_timeout.is_some());
    }

    #[test]
    fn settings_defaults() {
        let cs = ConnectionString::parse("provider=mysql");
        let s = parse_settings(&cs).unwrap();
        assert_eq!(s.host, "127.0.0.1");
        assert_eq!(s.port, 3306);
        assert_eq!(s.user, "root");
        assert_eq!(s.database, None);
        assert_eq!(s.read_timeout, None, "缺省不设读超时");
        assert_eq!(s.write_timeout, None, "缺省不设写超时");
    }

    /// 读写超时：秒级；`0` 与缺省同义（不设，避免给 mysql crate 传零值 Duration）。
    #[test]
    fn read_write_timeout_parsing() {
        let cs = ConnectionString::parse(
            "Server=x;provider=mysql;ReadTimeout=45;WriteTimeout=30",
        );
        let s = parse_settings(&cs).unwrap();
        assert_eq!(s.read_timeout, Some(Duration::from_secs(45)));
        assert_eq!(s.write_timeout, Some(Duration::from_secs(30)));

        let cs = ConnectionString::parse("Server=x;provider=mysql;ReadTimeout=0");
        assert_eq!(parse_settings(&cs).unwrap().read_timeout, None);

        let cs = ConnectionString::parse("Server=x;provider=mysql;ReadTimeout=abc");
        assert!(parse_settings(&cs).is_err(), "非法值应报错");
    }

    /// 错误分类：业务/语句级错误不丢连接；SQLSTATE 08 / 连接类错误码 / IO 错误走连接级。
    #[test]
    fn error_classification_separates_connection_and_business() {
        let server_err = |code: u16, state: &str| {
            mysql::Error::MySqlError(mysql::MySqlError {
                code,
                state: state.to_string(),
                message: "x".to_string(),
            })
        };
        let prefix = |e: Error| match e {
            Error::Db(msg) => msg,
            other => panic!("应为 Db 错误：{other:?}"),
        };
        // 业务 / 语句级：不丢连接
        for e in [server_err(1062, "23000"), server_err(1461, "42000")] {
            let msg = prefix(map_err(e));
            assert!(msg.starts_with("MySQL 错误："), "应保持连接：{msg}");
        }
        // 服务端连接类：SQLSTATE 08 或连接类错误码 → 连接级
        for e in [
            server_err(1040, "08004"),
            server_err(1053, "08S01"),
            server_err(1159, "08S01"),
        ] {
            let msg = prefix(map_err(e));
            assert!(msg.starts_with("MySQL 连接异常："), "应判连接级：{msg}");
        }
        // IO 错误 → 连接级
        let e = mysql::Error::IoError(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "x",
        ));
        let msg = prefix(map_err(e));
        assert!(msg.starts_with("MySQL 连接异常："), "IO 错误应判连接级：{msg}");
    }

    /// 表名比对必须跟服务器规则走：`lower_case_table_names = 0`（Linux 默认）上
    /// `Area` 与 `area` 是两张表，用 `LOWER()` 比会把「不存在」误判成「存在」。
    #[test]
    fn table_name_match_follows_server_case_rule() {
        assert_eq!(table_name_match_condition(true), "BINARY table_name = ?");
        assert_eq!(
            table_name_match_condition(false),
            "LOWER(table_name) = LOWER(?)"
        );
    }

    #[test]
    fn ssl_mode_parsing() {
        // 显式 None/Disabled → 明文
        let cs = ConnectionString::parse("Server=x;provider=mysql;SslMode=None");
        assert_eq!(parse_settings(&cs).unwrap().ssl_mode, None);
        // 缺省 → Preferred（对齐 MySqlConnector）
        let cs = ConnectionString::parse("Server=x;provider=mysql");
        assert_eq!(
            parse_settings(&cs).unwrap().ssl_mode,
            Some(MysqlSslMode::Preferred)
        );
        // 各校验级别
        let cs = ConnectionString::parse("Server=x;provider=mysql;SslMode=Required");
        assert_eq!(
            parse_settings(&cs).unwrap().ssl_mode,
            Some(MysqlSslMode::Required)
        );
        let cs = ConnectionString::parse("Server=x;provider=mysql;SslMode=VerifyCA");
        assert_eq!(
            parse_settings(&cs).unwrap().ssl_mode,
            Some(MysqlSslMode::VerifyCa)
        );
        // 无效值报错
        let cs = ConnectionString::parse("Server=x;provider=mysql;SslMode=Bogus");
        assert!(parse_settings(&cs).is_err());
    }

    /// MySQL TLS 建连前必须能解析 rustls 默认提供者（否则内核 panic → 调用方只看到
    /// `io: Peer disconnected`）。`ensure_rustls_provider` 需让 `ClientConfig::builder()` 可用。
    #[cfg(feature = "tls-rustls")]
    #[test]
    fn rustls_default_provider_available_for_mysql_tls() {
        ensure_rustls_provider();
        let _cfg = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
    }

    /// 客户端证书按后端特性区分：rustls 接受 PEM，native-tls 明确报错。
    #[test]
    fn ssl_client_cert_by_backend() {
        let cs = ConnectionString::parse("Server=x;provider=mysql;SslCert=c.pem;SslKey=k.pem");
        #[cfg(feature = "tls-rustls")]
        {
            let settings = parse_settings(&cs).unwrap();
            assert_eq!(settings.ssl_client_cert.as_deref(), Some("c.pem"));
            assert_eq!(settings.ssl_client_key.as_deref(), Some("k.pem"));
            // PEM 客户端证书进入 TLS 选项
            assert!(build_ssl_opts(&settings).client_identity().is_some());
        }
        #[cfg(not(feature = "tls-rustls"))]
        {
            let err = parse_settings(&cs).unwrap_err().to_string();
            assert!(err.contains("客户端证书"), "{err}");
            assert!(err.contains("tls-rustls"), "{err}");
        }
    }

    #[cfg(any(feature = "tls-native", feature = "tls-rustls"))]
    #[test]
    fn ssl_opts_flags_by_mode() {
        let settings = |conn: &str| parse_settings(&ConnectionString::parse(conn)).unwrap();

        // Required：只加密，不校验证书与主机名
        let opts = build_ssl_opts(&settings("Server=x;provider=mysql;SslMode=Required"));
        assert!(opts.accept_invalid_certs());
        assert!(opts.skip_domain_validation());

        // VerifyCA：校验证书链、不校验主机名
        let opts = build_ssl_opts(&settings("Server=x;provider=mysql;SslMode=VerifyCA"));
        assert!(!opts.accept_invalid_certs());
        assert!(opts.skip_domain_validation());

        // VerifyFull：全量校验；根证书写入
        let opts = build_ssl_opts(&settings(
            "Server=x;provider=mysql;SslMode=VerifyFull;SslCa=ca.pem",
        ));
        assert!(!opts.accept_invalid_certs());
        assert!(!opts.skip_domain_validation());
        assert_eq!(opts.root_cert_path(), Some(std::path::Path::new("ca.pem")));
    }

    #[test]
    fn value_binding_conversions() {
        assert!(matches!(dbvalue_to_mysql(&DbValue::Null), Value::NULL));
        assert!(matches!(
            dbvalue_to_mysql(&DbValue::Bool(true)),
            Value::Int(1)
        ));
        assert!(matches!(dbvalue_to_mysql(&DbValue::Int(5)), Value::Int(5)));
        assert!(matches!(
            dbvalue_to_mysql(&DbValue::Float(1.5)),
            Value::Double(_)
        ));

        let d = "12.3400".parse::<rust_decimal::Decimal>().unwrap();
        match dbvalue_to_mysql(&DbValue::Decimal(d)) {
            Value::Bytes(b) => assert_eq!(String::from_utf8(b).unwrap(), "12.3400"),
            other => panic!("Decimal 应以文本传输：{other:?}"),
        }

        let dt = chrono::NaiveDate::from_ymd_opt(2026, 9, 26)
            .unwrap()
            .and_hms_micro_opt(18, 1, 2, 123_456)
            .unwrap();
        match dbvalue_to_mysql(&DbValue::DateTime(dt)) {
            Value::Date(2026, 9, 26, 18, 1, 2, 123456) => {}
            other => panic!("DateTime 应以原生日期传输：{other:?}"),
        }
    }

    #[test]
    fn value_reading_conversions() {
        let text_meta = ValueMeta {
            is_bit: false,
            is_binary: false,
            is_json: false,
            is_vector: false,
        };
        let blob_meta = ValueMeta {
            is_bit: false,
            is_binary: true,
            is_json: false,
            is_vector: false,
        };
        let bit_meta = ValueMeta {
            is_bit: true,
            is_binary: true,
            is_json: false,
            is_vector: false,
        };
        // JSON 列的字符集是 binary（带 BINARY_FLAG），但仍应还原为文本而非 Blob
        let json_meta = ValueMeta {
            is_bit: false,
            is_binary: true,
            is_json: true,
            is_vector: false,
        };
        // 向量列：原生线格式（小端 FLOAT32）读成文本 `[x,y,z]`；已是文本的形态原样保留
        let vector_meta = ValueMeta {
            is_bit: false,
            is_binary: true,
            is_json: false,
            is_vector: true,
        };
        let mut raw = Vec::new();
        for v in [1.0f32, -2.5, 3.25] {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            mysql_to_dbvalue(Value::Bytes(raw), &vector_meta).as_str(),
            Some("[1,-2.5,3.25]")
        );
        assert_eq!(
            mysql_to_dbvalue(Value::Bytes(b"[1,2,3]".to_vec()), &vector_meta).as_str(),
            Some("[1,2,3]")
        );

        assert!(mysql_to_dbvalue(Value::NULL, &text_meta).is_null());
        assert_eq!(
            mysql_to_dbvalue(Value::Int(-3), &text_meta).as_i64(),
            Some(-3)
        );
        assert_eq!(
            mysql_to_dbvalue(Value::UInt(7), &text_meta).as_i64(),
            Some(7)
        );
        assert_eq!(
            mysql_to_dbvalue(Value::Bytes(b"hello".to_vec()), &text_meta).as_str(),
            Some("hello")
        );
        // 二进制列 → Blob（即便内容是合法 UTF-8 也不当文本）
        assert!(matches!(
            mysql_to_dbvalue(Value::Bytes(b"hello".to_vec()), &blob_meta),
            DbValue::Blob(_)
        ));
        // JSON 列 → 文本（即便驱动带了 BINARY_FLAG）
        assert_eq!(
            mysql_to_dbvalue(Value::Bytes(br#"{"a":1}"#.to_vec()), &json_meta).as_str(),
            Some(r#"{"a":1}"#)
        );
        // BIT(1)：单字节 0x01 → 1
        assert_eq!(
            mysql_to_dbvalue(Value::Bytes(vec![1]), &bit_meta).as_i64(),
            Some(1)
        );
        // BIT(9)：0x01 0x00 → 256
        assert_eq!(
            mysql_to_dbvalue(Value::Bytes(vec![1, 0]), &bit_meta).as_i64(),
            Some(256)
        );

        // 非法日期 → 文本兜底
        let bad = mysql_to_dbvalue(Value::Date(0, 0, 0, 0, 0, 0, 0), &text_meta);
        assert_eq!(bad.as_str(), Some("0000-00-00 00:00:00.000000"));

        // 合法日期 → DateTime（含微秒）
        let good = mysql_to_dbvalue(Value::Date(2026, 9, 26, 18, 1, 2, 123456), &text_meta);
        let dt = good.as_datetime().unwrap();
        assert_eq!(dt.to_string(), "2026-09-26 18:01:02.123456");
    }
}
