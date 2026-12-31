//! 数据访问层：对应 DH.NCode 的 `DAL`（连接管理）与实体表操作。
//!
//! 职责：
//! - 解析 XCode 风格的连接串（`Data Source=..;Provider=SQLite;ShowSql=false`）
//! - 按模型同步数据库结构（建表 / 补列，对应 XCode 的反向工程与迁移）
//! - 提供实体表的增删改查（与 `SqlSession` 组合使用，会话可复用可独立）

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use crate::cache::{EntityCache, SingleCache};
use crate::catalog::ColumnInfo;
use crate::dialect::{DatabaseKind, ServerInfo, SqlFeatures};
use crate::error::{Error, Result};
use crate::migration::Migration;
use crate::model::{ColumnMeta, EntityModel, TableMeta};
use crate::pool::{PoolOptions, PoolStats, SessionPool};
use crate::query::{Query, Where};
use crate::readwrite::ReadWriteStrategy;
use crate::session::{DbRow, RowSet, SqlSession};
use crate::sqlbuild;
use crate::sqlbuild::BatchWriteMode;
use crate::sqlite::SqliteSession;
use crate::value::DbValue;

/// 连接串：大小写无关的键值对（`key=value` 以 `;` 分隔）。
#[derive(Debug, Clone)]
pub struct ConnectionString {
    /// 原始连接串
    raw: String,
    /// 小写键 → (原键, 值)
    items: BTreeMap<String, (String, String)>,
}

/// 按 `;` 拆分连接串的分段，**引号内的 `;` 不拆分**。
///
/// 只有 `"` 与 `'` 两种引号；引号内连续两个同种引号表示一个字面引号（`""` → `"`）。
/// 引号不配对时按普通字符处理（不报错，保持宽松）。
fn split_parts(raw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) if ch == q => {
                current.push(ch);
                if chars.peek() == Some(&q) {
                    // 连续两个同种引号 = 一个字面引号，留在原文里交给 `unquote_value` 处理
                    current.push(q);
                    chars.next();
                } else {
                    quote = None;
                }
            }
            Some(_) => current.push(ch),
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    current.push(ch);
                }
                ';' => {
                    parts.push(std::mem::take(&mut current));
                }
                _ => current.push(ch),
            },
        }
    }
    parts.push(current);
    parts
}

/// 去掉值的包裹引号并把 `""`/`''` 还原成单个引号（无引号时只做首尾空白裁剪）。
fn unquote_value(raw: &str) -> String {
    let text = raw.trim();
    let Some(quote) = text.chars().next().filter(|c| *c == '"' || *c == '\'') else {
        return text.to_string();
    };
    if text.len() < 2 || !text.ends_with(quote) {
        return text.to_string();
    }
    let inner = &text[quote.len_utf8()..text.len() - quote.len_utf8()];
    inner.replace(&format!("{quote}{quote}"), &quote.to_string())
}

/// 需要引号包裹时加引号（`;` / `"` / 首尾空格会让裸值解析出歧义）。
fn quote_value(value: &str) -> String {
    let need = value.contains(';')
        || value.contains('"')
        || value.starts_with(' ')
        || value.ends_with(' ');
    if need {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

impl ConnectionString {
    /// 解析连接串。
    ///
    /// **支持引号包裹的值**（与 `MySql.Data` / `Npgsql` 等 .NET 驱动的连接串写法一致）：
    /// `Pwd="a;b"` 里的 `;` 不算分隔符，`""` 表示一个字面双引号。
    ///
    /// 为什么要有这一条：口令里带 `;`（或首尾空格）时，裸写会被切成两段、后面那段被当成新键丢弃，
    /// 于是「同一份连接串 C# 连得上、这边连不上（`ERROR 1045 Access denied`）」。
    /// 加引号是 .NET 侧既有的写法，本库必须按同一规则解析，否则两边行为对不上。
    pub fn parse(raw: &str) -> Self {
        let mut items = BTreeMap::new();
        for part in split_parts(raw) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some((key, value)) = part.split_once('=')
                && !key.trim().is_empty()
            {
                let key = key.trim();
                items.insert(
                    key.to_ascii_lowercase(),
                    (key.to_string(), unquote_value(value)),
                );
            }
        }
        Self {
            raw: raw.to_string(),
            items,
        }
    }

    /// 原始连接串。
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// 设置项（插入或覆盖，键大小写不敏感，对齐 `ConnectionStringBuilder` 索引器）。
    /// <param name="key">键</param>
    /// <param name="value">值</param>
    pub fn set(&mut self, key: &str, value: &str) {
        self.items.insert(
            key.to_ascii_lowercase(),
            (key.to_string(), value.to_string()),
        );
    }

    /// 尝试添加项，已存在则失败（对齐 `TryAdd`）。
    /// <param name="key">键</param>
    /// <param name="value">值</param>
    /// <returns>是否添加成功</returns>
    pub fn try_add(&mut self, key: &str, value: &str) -> bool {
        if self.items.contains_key(&key.to_ascii_lowercase()) {
            return false;
        }
        self.set(key, value);
        true
    }

    /// 删除项（对齐 `Remove`）。
    /// <param name="key">键</param>
    /// <returns>是否存在并删除</returns>
    pub fn remove(&mut self, key: &str) -> bool {
        self.items.remove(&key.to_ascii_lowercase()).is_some()
    }

    /// 获取并删除项（对齐 `TryGetAndRemove`）。
    /// <param name="key">键</param>
    /// <returns>项的值（含空值时也返回，以对齐 C# 的 out 语义）；不存在时为 None</returns>
    pub fn try_get_and_remove(&mut self, key: &str) -> Option<String> {
        self.items
            .remove(&key.to_ascii_lowercase())
            .map(|(_, value)| value)
    }

    /// 重新组装连接串（小写键排序、保留键的原始大小写；对齐 `ConnectionString` 属性）。
    ///
    /// 值含 `;`、`"` 或首尾空格时**自动加引号**（引号内 `""` 表示字面双引号），
    /// 保证 [`ConnectionString::parse`] 能原样读回，不会把口令截断。
    pub fn to_connection_string(&self) -> String {
        self.items
            .values()
            .map(|(key, value)| format!("{key}={}", quote_value(value)))
            .collect::<Vec<_>>()
            .join(";")
    }

    /// 取值（忽略键大小写）。
    pub fn get(&self, key: &str) -> Option<&str> {
        match self.items.get(&key.to_ascii_lowercase()) {
            Some((_, v)) if !v.is_empty() => Some(v),
            _ => None,
        }
    }

    /// `provider=` 值。
    pub fn provider(&self) -> Option<&str> {
        self.get("provider")
    }

    /// 数据源（文件路径/数据库名），兼容多种写法。
    pub fn data_source(&self) -> Option<&str> {
        ["data source", "datasource", "filename", "file", "database"]
            .iter()
            .find_map(|k| self.get(k))
    }

    /// 服务器地址（`Server` / `Host` / `Address` / `Data Source`；**不含端口**）。
    ///
    /// 对齐 .NET 各驱动的常见写法；SQLite 下返回的是文件路径，调用方需先判 `provider`。
    /// SQL Server 的 `Server=tcp:host,1433` 会原样返回（含协议前缀与逗号端口）。
    pub fn server(&self) -> Option<&str> {
        ["server", "host", "address", "addr", "data source", "datasource"]
            .iter()
            .find_map(|k| self.get(k))
    }

    /// 端口（`Port=`；SQL Server 常写在 `Server=host,port` 里，那种写法下本方法返回 `None`）。
    pub fn port(&self) -> Option<&str> {
        self.get("port")
    }

    /// 库名（`Database` / `Initial Catalog` / `Catalog`）。
    pub fn database(&self) -> Option<&str> {
        ["database", "initial catalog", "catalog"]
            .iter()
            .find_map(|k| self.get(k))
    }

    /// 是否开启 SQL 输出（`ShowSql=true`，与 XCode 行为一致）。
    pub fn show_sql(&self) -> bool {
        self.get("showsql")
            .map(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
            .unwrap_or(false)
    }

    /// 探测数据库类型：
    /// 1. 有 `provider` 时按其解析
    /// 2. 否则根据数据源后缀推断 SQLite（`.db`/`.sqlite`/`:memory:`）
    pub fn kind(&self) -> Result<DatabaseKind> {
        if let Some(provider) = self.provider() {
            return DatabaseKind::from_provider(provider);
        }

        if let Some(source) = self.data_source() {
            let lower = source.to_ascii_lowercase();
            if lower == ":memory:"
                || lower.ends_with(".db")
                || lower.ends_with(".sqlite")
                || lower.ends_with(".sqlite3")
                || lower.ends_with(".db3")
            {
                return Ok(DatabaseKind::Sqlite);
            }
        }

        Err(Error::Unsupported(
            "无法识别数据库类型，请在连接串中指定 provider=sqlite/mysql/sqlserver/postgresql/oracle".into(),
        ))
    }
}

/// 数据访问层入口。
pub struct Dal {
    /// 连接串
    conn_str: ConnectionString,
    /// 数据库类型
    kind: DatabaseKind,
    /// 数据模型（可选；结构迁移与表操作需要）
    model: Option<Arc<EntityModel>>,
    /// 是否输出执行的 SQL
    show_sql: bool,
    /// 迁移档位（生效值：连接串 > 模型 Option > 缺省 On，与 DH.NCode 一致）
    migration: Migration,
    /// 连接串显式指定的档位（用于与模型级配置的优先级判定）
    conn_migration: Option<Migration>,
    /// 实体缓存注册表（按表共享，对应 DH.NCode 的 `Meta.Cache`；读多写少 → RwLock）
    pub(crate) entity_caches: RwLock<HashMap<String, Arc<EntityCache>>>,
    /// 单对象缓存注册表（按表共享，对应 DH.NCode 的 `Meta.SingleCache`）
    pub(crate) single_caches: RwLock<HashMap<String, Arc<SingleCache>>>,
    /// 字段缓存注册表（表（小写）→ 列（小写）→ 共享实例；对应 DH.NCode 的 `FieldCache<T>`）
    pub(crate) field_caches:
        RwLock<HashMap<String, HashMap<String, Arc<crate::cache::FieldCache>>>>,
    /// 是否注册过任一类缓存（写入路径快路：无缓存时零锁零分配）
    pub(crate) has_caches: AtomicBool,
    /// 表行数缓存（表名→（行数, 时刻）；对应 C# `EntitySession.Count` 的 60 秒缓存；读多写少用 RwLock）
    pub(crate) count_cache: RwLock<HashMap<String, (i64, std::time::Instant)>>,
    /// 模型表名索引（小写实体名/物理表名 → 表下标；避免每次操作线性扫 176 表）
    table_index: OnceLock<HashMap<String, usize>>,
    /// 服务端版本（启动时探测一次并缓存；`None` = 未探测 → SQL 生成用最保守写法）
    server: OnceLock<ServerInfo>,
    /// 时间分表规格（表名 → 规格；解析期算一次，未命中即"不分表"）
    shard_specs: OnceLock<HashMap<String, Arc<crate::model::ShardSpec>>>,
    /// 会话连接池（懒创建；`Pooling=false` 时不使用）
    pool: OnceLock<Arc<SessionPool>>,
    /// 是否启用连接池
    pool_enabled: bool,
    /// 连接是否只读（连接串 `Readonly=true`；对应 C# `DbBase.Readonly`）
    readonly: AtomicBool,
    /// 只读副本（对应 C# `DAL.Reads`；读操作轮询分流）
    read_replicas: RwLock<Arc<Vec<Arc<Dal>>>>,
    /// 是否有可用副本（读路径快路：false 时直接走主库，零锁零分配）
    has_replicas: AtomicBool,
    /// 读写分离策略是否需要判定（有忽略表或全局切主库）；false 时读路径免锁
    rw_needs_check: AtomicBool,
    /// 读写分离策略（运行期可调）
    rw_strategy: RwLock<ReadWriteStrategy>,
    /// 副本轮询计数器
    read_cursor: AtomicUsize,
    /// 已按模型对齐过结构的**分表**（物理表名小写；`DeviceData_yyyyMMdd` 这种）。
    ///
    /// `sync_schema` 只遍历模型表（基表），按天分表不在模型表列表里 —— 模型新增列后
    /// 旧版建出的分表永远缺列（2026-12-24 线上：重启后仍 `Unknown column 'TenantId'`）。
    /// 对齐放在 `ensure_shard_table`：本进程首次见到该分表时按模型补列/对齐索引，
    /// 之后靠本集合跳过（写入热路径每条都会调 `ensure_shard_table`，不能逐次查列）。
    shard_aligned: RwLock<HashSet<String>>,
}

/// 只读连接上的会话包装：写操作直接报错、不发 SQL。
///
/// 对应 C# `DAL_DbOperate` 的 `if (Db.Readonly) throw new InvalidOperationException(..)`。
/// 只在**只读连接**上包装（主库连接零额外开销）。
struct ReadOnlySession {
    inner: Box<dyn SqlSession>,
    kind: DatabaseKind,
}

impl ReadOnlySession {
    fn deny(&self, action: &str) -> Error {
        Error::Unsupported(format!(
            "数据连接[{:?}]只读（Readonly=true），禁止执行{action}",
            self.kind
        ))
    }
}

impl SqlSession for ReadOnlySession {
    fn kind(&self) -> DatabaseKind {
        self.kind
    }

    fn execute(&mut self, _sql: &str, _params: &[DbValue]) -> Result<u64> {
        Err(self.deny("写入语句"))
    }

    fn query(&mut self, sql: &str, params: &[DbValue]) -> Result<RowSet> {
        self.inner.query(sql, params)
    }

    fn begin(&mut self) -> Result<()> {
        // 事务必然意味着写入意图，只读连接直接拒绝（对齐"只读连接禁止写"语义）
        Err(self.deny("事务"))
    }

    fn commit(&mut self) -> Result<()> {
        self.inner.commit()
    }

    fn rollback(&mut self) -> Result<()> {
        self.inner.rollback()
    }

    fn last_identity(&mut self) -> Result<i64> {
        self.inner.last_identity()
    }

    fn last_identity_of(&mut self, table: &str) -> Result<i64> {
        self.inner.last_identity_of(table)
    }

    /// 只读连接：原生批量插入也是写入 → 直接拒绝（与 [`Self::execute`] 一致）。
    fn insert_rows_native(
        &mut self,
        _table: &str,
        _columns: &[&str],
        _rows: &[Vec<DbValue>],
    ) -> Result<u64> {
        Err(self.deny("批量写入"))
    }

    fn table_exists(&mut self, table: &str) -> Result<bool> {
        self.inner.table_exists(table)
    }

    fn table_columns(&mut self, table: &str) -> Result<Vec<String>> {
        self.inner.table_columns(table)
    }

    fn catalog_tables(&mut self) -> Result<Option<Vec<crate::catalog::TableInfo>>> {
        self.inner.catalog_tables()
    }
}

/// 批量写入的列项视图：让 owned（`String` 列名）与借用（`&str` 列名）两种行共用同一套执行逻辑。
pub(crate) trait BatchField {
    /// 列名。
    fn name(&self) -> &str;
    /// 列值。
    fn value(&self) -> &DbValue;
}

impl BatchField for (String, DbValue) {
    fn name(&self) -> &str {
        &self.0
    }

    fn value(&self) -> &DbValue {
        &self.1
    }
}

impl BatchField for (&str, DbValue) {
    fn name(&self) -> &str {
        self.0
    }

    fn value(&self) -> &DbValue {
        &self.1
    }
}

impl BatchField for (&str, &DbValue) {
    fn name(&self) -> &str {
        self.0
    }

    fn value(&self) -> &DbValue {
        self.1
    }
}

/// 批量写入的行视图（`Vec<列项>`）：owned 与借用两种行共用。
pub(crate) trait BatchRow {
    /// 按位置取 `(列名, 值)`。
    fn get(&self, index: usize) -> Option<(&str, &DbValue)>;
    /// 按列名取值（忽略大小写）。
    fn find_value(&self, column: &str) -> Option<&DbValue>;
}

impl<F: BatchField> BatchRow for Vec<F> {
    fn get(&self, index: usize) -> Option<(&str, &DbValue)> {
        self.as_slice()
            .get(index)
            .map(|field| (field.name(), field.value()))
    }

    fn find_value(&self, column: &str) -> Option<&DbValue> {
        self.iter()
            .find(|field| field.name().eq_ignore_ascii_case(column))
            .map(BatchField::value)
    }
}

/// 连接串 → 池配置（`PoolMinSize` / `PoolMaxSize` / `PoolIdleTime` / `PoolMaxLifetime` /
/// `ValidateAfterIdle` / `LeakDetectionThreshold`，单位秒；缺省对齐 C#）。
///
/// 说明：`PoolMaxSize` 是**连接总数上限（借出中 + 空闲）**，默认 [`crate::pool::DEFAULT_MAX_CONNECTIONS`]（64）；
/// 早于 2026-12-24 只是「空闲上限」（活跃不限）——高并发突发会无限建连、每连接缓存最多 64 条
/// 预处理语句，撞 MySQL `max_prepared_stmt_count`（ERROR 1461）。`0` = 不限制且不缓存空闲。
/// `PoolMaxLifetime` 默认 1800 秒（到期丢弃重建）；`ValidateAfterIdle` 默认 1 秒（空闲超过则借出前 ping）；
/// `LeakDetectionThreshold` 默认 60 秒（借出超过则 warn 告警，`0` = 关闭）。
/// `PoolIdleTime` 过小会让低频 IoT 服务每次请求都重新建连（建连 ≈ 3~4 次往返），建议 300 秒以上。
fn pool_options_from(conn: &ConnectionString) -> (PoolOptions, usize) {
    let mut options = PoolOptions::default();
    // 仅当连接串**显式**指定 `PoolMinSize` 时才预热（默认保持按需创建，不改变既有行为）
    let mut prewarm = 0usize;
    if let Some(value) = conn.get("poolmaxsize").or(conn.get("maxpoolsize"))
        && let Ok(size) = value.trim().parse::<usize>()
    {
        options.max = size;
    }
    if let Some(value) = conn.get("poolminsize").or(conn.get("minpoolsize"))
        && let Ok(size) = value.trim().parse::<usize>()
    {
        options.min = size;
        prewarm = size;
    }
    if let Some(value) = conn.get("poolidletime").or(conn.get("idletimeout"))
        && let Ok(seconds) = value.trim().parse::<u64>()
    {
        options.idle_time = Duration::from_secs(seconds);
    }
    if let Some(value) = conn
        .get("poolmaxlifetime")
        .or(conn.get("connectionlifetime"))
        && let Ok(seconds) = value.trim().parse::<u64>()
    {
        options.max_lifetime = Duration::from_secs(seconds);
    }
    if let Some(value) = conn.get("validateafteridle")
        && let Ok(seconds) = value.trim().parse::<u64>()
    {
        options.validate_after_idle = Duration::from_secs(seconds);
    }
    if let Some(value) = conn.get("leakdetectionthreshold")
        && let Ok(seconds) = value.trim().parse::<u64>()
    {
        options.leak_threshold = Duration::from_secs(seconds);
    }
    (options, prewarm)
}

/// 直接创建会话（不走连接池；供 `Pooling=false` 与池工厂使用）。
fn create_session(kind: DatabaseKind, conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    // network：SQL 转发到远端 XCode/DbServer（远端类型由 `Dal::open` 登录探明）
    if crate::network::is_network(conn_str) {
        return Ok(Box::new(crate::network::NetworkSession::new(
            conn_str, kind,
        )?));
    }
    match kind {
        DatabaseKind::Sqlite => {
            let path = conn_str.data_source().ok_or_else(|| {
                Error::Model("SQLite 连接串缺少 Data Source（数据库文件路径）".into())
            })?;
            let options = crate::sqlite::SqliteOptions::from_connection_string(conn_str);
            Ok(Box::new(SqliteSession::open_with_options(path, &options)?))
        }
        DatabaseKind::MySql => open_mysql(conn_str),
        DatabaseKind::SqlServer => open_sqlserver(conn_str),
        // 国产 PG 系（金仓/瀚高/海量）：同 PG 协议，复用 PostgreSQL 驱动
        // （连接串里的 provider 仍写各自品牌；`DatabaseKind::name()` 保留品牌名）
        DatabaseKind::PostgreSql
        | DatabaseKind::KingBase
        | DatabaseKind::HighGo
        | DatabaseKind::VastBase => open_postgres(conn_str),
        DatabaseKind::Oracle => open_oracle(conn_str),
        DatabaseKind::DuckDb => {
            #[cfg(feature = "duckdb")]
            {
                Ok(Box::new(crate::duckdb::DuckDbSession::open(conn_str)?))
            }
            #[cfg(not(feature = "duckdb"))]
            {
                Err(Error::Unsupported(
                    "DuckDB 驱动未随本次构建编译：请使用 `cargo build --features duckdb` 启用\
                     （内嵌 DuckDB 需要 CMake 构建，见 README）"
                        .into(),
                ))
            }
        }
        DatabaseKind::Firebird => open_firebird(conn_str),
        DatabaseKind::ClickHouse => open_clickhouse(conn_str),
        DatabaseKind::TDengine => open_tdengine(conn_str),
        DatabaseKind::InfluxDb => open_influxdb(conn_str),
        DatabaseKind::Hana => open_hana(conn_str),
        DatabaseKind::MongoDb => open_mongodb(conn_str),
        DatabaseKind::SurrealDb => open_surreal(conn_str),
        // ODBC 桥：DB2 / 达梦 / IRIS / Access 共用一套通用驱动
        DatabaseKind::Db2 | DatabaseKind::DaMeng | DatabaseKind::Iris | DatabaseKind::Access => {
            open_odbc(kind, conn_str)
        }
    }
}

// ———— 驱动打开辅助：未编译的驱动返回可操作的提示（对应 driver-* 特性）————

/// 未启用某驱动时的统一错误提示。
#[allow(dead_code)]
fn driver_missing(driver: &str, feature: &str) -> Error {
    Error::Unsupported(format!(
        "本构建未包含 {driver} 驱动：请在 Cargo.toml 启用 Pek.RCode 特性 `{feature}`（或 `all-drivers`）后重新构建"
    ))
}

#[cfg(feature = "driver-mysql")]
fn open_mysql(conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::mysql::MysqlSession::open(conn_str)?))
}
#[cfg(not(feature = "driver-mysql"))]
fn open_mysql(_conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing("MySQL", "driver-mysql"))
}

#[cfg(feature = "driver-sqlserver")]
fn open_sqlserver(conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::mssql::MssqlSession::open(conn_str)?))
}
#[cfg(not(feature = "driver-sqlserver"))]
fn open_sqlserver(_conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing("SQL Server", "driver-sqlserver"))
}

#[cfg(feature = "driver-postgresql")]
fn open_postgres(conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::postgres::PostgresSession::open(conn_str)?))
}
#[cfg(not(feature = "driver-postgresql"))]
fn open_postgres(_conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing("PostgreSQL", "driver-postgresql"))
}

#[cfg(feature = "driver-oracle")]
fn open_oracle(conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::oracle::OracleSession::open(conn_str)?))
}
#[cfg(not(feature = "driver-oracle"))]
fn open_oracle(_conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing("Oracle", "driver-oracle"))
}

#[cfg(feature = "driver-firebird")]
fn open_firebird(conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::firebird::FirebirdSession::open(conn_str)?))
}
#[cfg(not(feature = "driver-firebird"))]
fn open_firebird(_conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing("Firebird", "driver-firebird"))
}

#[cfg(feature = "driver-clickhouse")]
fn open_clickhouse(conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::clickhouse::ClickHouseSession::open(
        conn_str,
    )?))
}
#[cfg(not(feature = "driver-clickhouse"))]
fn open_clickhouse(_conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing("ClickHouse", "driver-clickhouse"))
}

#[cfg(feature = "driver-tdengine")]
fn open_tdengine(conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::tdengine::TDengineSession::open(conn_str)?))
}
#[cfg(not(feature = "driver-tdengine"))]
fn open_tdengine(_conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing("TDengine", "driver-tdengine"))
}

#[cfg(feature = "driver-influxdb")]
fn open_influxdb(conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::influxdb::InfluxDbSession::open(conn_str)?))
}
#[cfg(not(feature = "driver-influxdb"))]
fn open_influxdb(_conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing("InfluxDB", "driver-influxdb"))
}

#[cfg(feature = "driver-hana")]
fn open_hana(conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::hana::HanaSession::open(conn_str)?))
}
#[cfg(not(feature = "driver-hana"))]
fn open_hana(_conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing("SAP HANA", "driver-hana"))
}

#[cfg(feature = "driver-mongodb")]
fn open_mongodb(conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::mongodb::MongoSession::open(conn_str)?))
}
#[cfg(not(feature = "driver-mongodb"))]
fn open_mongodb(_conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing("MongoDB", "driver-mongodb"))
}

#[cfg(feature = "driver-surreal")]
fn open_surreal(conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::surreal::SurrealSession::open(conn_str)?))
}
#[cfg(not(feature = "driver-surreal"))]
fn open_surreal(_conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing("SurrealDB", "driver-surreal"))
}

#[cfg(feature = "driver-odbc")]
fn open_odbc(kind: DatabaseKind, conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Ok(Box::new(crate::odbc::OdbcSession::open(kind, conn_str)?))
}
#[cfg(not(feature = "driver-odbc"))]
fn open_odbc(_kind: DatabaseKind, _conn_str: &ConnectionString) -> Result<Box<dyn SqlSession>> {
    Err(driver_missing(
        "ODBC（DB2/达梦/IRIS/Access）",
        "driver-odbc",
    ))
}

/// 服务端版本探测语句（按方言；没有版本接口的方言返回 `None`）。
fn version_probe_sql(kind: DatabaseKind) -> Option<&'static str> {
    match kind {
        DatabaseKind::MySql => Some("SELECT VERSION()"),
        DatabaseKind::PostgreSql
        | DatabaseKind::KingBase
        | DatabaseKind::HighGo
        | DatabaseKind::VastBase => Some("SELECT version()"),
        DatabaseKind::Sqlite | DatabaseKind::DuckDb => Some("SELECT sqlite_version()"),
        DatabaseKind::SqlServer => Some("SELECT @@VERSION"),
        _ => None,
    }
}

impl Dal {
    /// 仅按连接串创建（不加载模型，不做任何连接）。
    pub fn open(conn_str: &str) -> Result<Self> {
        let conn_str = ConnectionString::parse(conn_str);
        // network 驱动：远端类型登录后才能确定（对齐 XCode Network 的 Login → RawType）
        let kind = if crate::network::is_network(&conn_str) {
            crate::network::probe_remote_kind(&conn_str)?
        } else {
            conn_str.kind()?
        };
        let show_sql = conn_str.show_sql();
        // 连接池默认开启；`Pooling=false` 关闭（对齐 XCode 的连接池默认行为）
        let pool_enabled = conn_str
            .get("pooling")
            .map(|v| {
                !matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "false" | "0" | "no" | "off"
                )
            })
            .unwrap_or(true);
        // 迁移档位：连接串显式值优先（对应 DbBase 从连接串解析 Migration），否则默认 On
        //（与 XCodeSetting.Migration 默认值一致；模型级配置在 open_with_model 中补充）
        let conn_migration = conn_str.get("migration").and_then(Migration::parse);
        let migration = conn_migration.unwrap_or_default();
        // 连接只读：`Readonly=true` / `ReadOnly=1`（对齐 C# `DbBase` 从连接串解析）
        let readonly = conn_str
            .get("readonly")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "true" | "1" | "yes" | "on"
                )
            })
            .unwrap_or(false);
        Ok(Self {
            conn_str,
            kind,
            model: None,
            show_sql,
            migration,
            conn_migration,
            entity_caches: RwLock::new(HashMap::new()),
            single_caches: RwLock::new(HashMap::new()),
            has_caches: AtomicBool::new(false),
            field_caches: RwLock::new(HashMap::new()),
            count_cache: RwLock::new(HashMap::new()),
            table_index: OnceLock::new(),
            server: OnceLock::new(),
            shard_specs: OnceLock::new(),
            pool: OnceLock::new(),
            pool_enabled,
            readonly: AtomicBool::new(readonly),
            read_replicas: RwLock::new(Arc::new(Vec::new())),
            has_replicas: AtomicBool::new(false),
            rw_needs_check: AtomicBool::new(false),
            rw_strategy: RwLock::new(ReadWriteStrategy::new()),
            read_cursor: AtomicUsize::new(0),
            shard_aligned: RwLock::new(HashSet::new()),
        })
    }

    /// 创建并绑定数据模型（后续可执行建表迁移与表操作）。
    pub fn open_with_model(conn_str: &str, model: EntityModel) -> Result<Self> {
        let mut dal = Self::open(conn_str)?;
        // 模型级迁移档位：仅当连接串未显式指定时生效（对应 XCodeSetting.Migration）
        if dal.conn_migration.is_none()
            && let Some(m) = model.options.migration()
        {
            dal.migration = m;
        }
        dal.model = Some(Arc::new(model));
        Ok(dal)
    }

    /// 数据库类型。
    pub fn kind(&self) -> DatabaseKind {
        self.kind
    }

    /// **探测服务端版本并缓存**（幂等；启动时调用一次，后续全部读缓存）。
    ///
    /// 只做一次版本查询（MySQL/MariaDB `SELECT VERSION()`、PostgreSQL 系 `SELECT version()`、
    /// SQLite/DuckDB `SELECT sqlite_version()`、SQL Server `@@VERSION`），
    /// 结果存 [`Dal::server_info`]——**不会**在每个请求/每条 SQL 上重复探测。
    ///
    /// # 返回值
    /// 探测成功或已缓存返回 `Ok`；不支持的方言直接 `Ok`（视为未知版本，走保守语法）。
    pub fn detect_server(&self) -> Result<()> {
        if self.server.get().is_some() {
            return Ok(());
        }

        let Some(sql) = version_probe_sql(self.kind) else {
            return Ok(());
        };

        let mut session = self.open_session()?;
        let rows = session.query(sql, &[])?;
        let raw = rows
            .first()
            .and_then(|row| row.get(0))
            .map(|value| value.to_text())
            .unwrap_or_default();
        if raw.trim().is_empty() {
            return Err(Error::Db(format!("探测服务端版本失败：{sql} 返回空")));
        }

        let _ = self.server.set(ServerInfo::parse(&raw));
        Ok(())
    }

    /// 在**已有会话**上探测一次服务端版本并缓存（幂等；与 [`Dal::detect_server`] 共用同一份缓存）。
    ///
    /// 面向「先拿到会话、再按能力选 SQL」的路径：`Dal::open` 不做任何连接，也就不会探测版本；
    /// 调用方拿到会话后调本方法补一次，`sql_features()` 才能反映真实服务端（如 wodenbase 的
    /// `RETURNING`）。探测失败不报错——保持保守档（`sql_features()` 全关）。
    pub fn ensure_server(&self, session: &mut dyn SqlSession) {
        if self.server.get().is_some() {
            return;
        }
        let Some(sql) = version_probe_sql(self.kind) else {
            return;
        };
        if let Ok(rows) = session.query(sql, &[])
            && let Some(raw) = rows
                .first()
                .and_then(|row| row.get(0))
                .map(|value| value.to_text())
            && !raw.trim().is_empty()
        {
            let _ = self.server.set(ServerInfo::parse(&raw));
        }
    }

    /// 连接的服务端是否 wodenbase（未探测 = `false`）。
    ///
    /// 需先 [`Dal::detect_server`] 或 [`Dal::ensure_server`]；未探测时返回 `false`（走 MySQL 保守写法）。
    pub fn is_wodenbase(&self) -> bool {
        self.server
            .get()
            .is_some_and(|info| info.is_wodenbase)
    }

    /// 批量写入的默认批大小（按方言 + **运行时服务端探测**）。
    ///
    /// - wodenbase（走 MySQL 协议但批大小实测与 MySQL 不同）：[`crate::batch::WODENBASE_INSERT_BATCH_SIZE`] = 2000
    ///   （本机 release 1.2.1 实测：批 250/500/1000/2000/5000 → 20.0/23.2/24.8/**28.5**/20.7 万行/秒）；
    /// - 其余走 [`crate::batch::default_insert_batch_size`]（MySQL 500 / SurrealDB 500 / 其它 5000）。
    pub fn default_insert_batch_size(&self) -> usize {
        if self.is_wodenbase() {
            return crate::batch::WODENBASE_INSERT_BATCH_SIZE;
        }
        crate::batch::default_insert_batch_size(self.kind)
    }

    /// 服务端版本（未探测返回 `None`）。
    ///
    /// # 返回值
    /// 探测过的版本信息。
    pub fn server_info(&self) -> Option<&ServerInfo> {
        self.server.get()
    }

    /// 当前连接实际可用的 SQL 语法开关（未探测 = [`SqlFeatures::default`] 保守默认）。
    ///
    /// # 返回值
    /// 版本相关的语法开关。
    pub fn sql_features(&self) -> SqlFeatures {
        self.server
            .get()
            .map(|info| SqlFeatures::from_server(self.kind, info))
            .unwrap_or_default()
    }

    /// 连接串。
    pub fn connection_string(&self) -> &ConnectionString {
        &self.conn_str
    }

    /// 数据模型。
    pub fn model(&self) -> Option<&Arc<EntityModel>> {
        self.model.as_ref()
    }

    /// 替换数据模型。
    pub fn set_model(&mut self, model: EntityModel) {
        self.model = Some(Arc::new(model));
        // 模型变了 → 表名索引重建（OnceLock 可整体替换）
        self.table_index = OnceLock::new();
    }

    /// 模型表名索引（小写实体名与物理表名都指向同一个表下标）。
    fn table_index(&self) -> Result<&HashMap<String, usize>> {
        let model = self
            .model
            .as_ref()
            .ok_or_else(|| Error::Model("尚未加载数据模型".into()))?;
        Ok(self.table_index.get_or_init(|| {
            let mut map = HashMap::with_capacity(model.tables.len() * 4);
            for (i, table) in model.tables.iter().enumerate() {
                // 原名（生成代码传入字面量 = 零分配精确匹配）
                map.entry(table.name.clone()).or_insert(i);
                map.entry(table.effective_table_name().to_string())
                    .or_insert(i);
                // 小写（兼容大小写不一致的调用）
                map.entry(table.name.to_ascii_lowercase()).or_insert(i);
                map.entry(table.effective_table_name().to_ascii_lowercase())
                    .or_insert(i);
            }
            map
        }))
    }

    /// 设置 SQL 输出开关（覆盖连接串中的 `ShowSql`）。
    pub fn set_show_sql(&mut self, value: bool) {
        self.show_sql = value;
    }

    /// 迁移档位（生效值）。
    ///
    /// 来源优先级：连接串 `Migration=...` > 模型 `<Option><Migration>...` > 缺省 [`Migration::On`]。
    /// 表级档位（`<Table Migration="...">`）只能在此基础上收紧（`min(表级, 全局)`）。
    /// <returns>生效档位</returns>
    pub fn migration(&self) -> Migration {
        self.migration
    }

    /// 设置迁移档位（覆盖连接串与模型配置）。
    /// <param name="migration">档位</param>
    pub fn set_migration(&mut self, migration: Migration) {
        self.migration = migration;
    }

    /// 输出一条 SQL（开启 ShowSql 时）。
    pub fn log_sql(&self, sql: &str) {
        if self.show_sql {
            println!("[SQL] {sql}");
        }
    }

    /// 打开数据库会话（默认走连接池；`Pooling=false` 时每次新建）。
    ///
    /// 连接池按连接串（当前 `Dal`）共享，对应 C# 的 `ConnectionPool`：
    /// 优先复用空闲会话；空闲超时（默认 30 秒）或调用出错的会话在归还时关闭。
    pub fn open_session(&self) -> Result<Box<dyn SqlSession>> {
        let session = if !self.pool_enabled {
            create_session(self.kind, &self.conn_str)?
        } else {
            self.session_pool().checkout()?
        };
        // 只读连接：写操作直接报错（对齐 C# `if (Db.Readonly) throw`），不发 SQL
        if self.is_readonly() {
            return Ok(Box::new(ReadOnlySession {
                inner: session,
                kind: self.kind,
            }));
        }
        Ok(session)
    }

    /// 连接是否只读（连接串 `Readonly=true`；对应 C# `DbBase.Readonly`）。
    pub fn is_readonly(&self) -> bool {
        self.readonly.load(Ordering::Relaxed)
    }

    /// 打开一个**只读会话**（供 [`crate::store::SharedStore::with_read_session`] 的只读池使用）。
    ///
    /// 与 [`Self::open_session`] 的差别：SQLite 连接追加 `PRAGMA query_only=ON`，
    /// 任何写入都会被数据库层直接拒绝（`attempt to write a readonly database`）。
    ///
    /// **语义边界**：只读池里跑写 SQL 属于调用方 bug，必须尽早暴露，不能“借用读连接偷偷写”。
    /// 其它数据库类型没有进程内读写互斥问题，直接复用普通会话。
    pub fn open_read_session(&self) -> Result<Box<dyn SqlSession>> {
        if self.kind != DatabaseKind::Sqlite {
            return self.open_session();
        }
        let path = self.conn_str.data_source().ok_or_else(|| {
            Error::Model("SQLite 连接串缺少 Data Source（数据库文件路径）".into())
        })?;
        let mut options = crate::sqlite::SqliteOptions::from_connection_string(&self.conn_str);
        options.query_only = true;
        // 读连接不负责设置日志模式：写连接已在首开时把库切到 WAL；
        // 在这里再设一次只会白抢一次写锁（只读文件上还会失败）。
        options.journal_mode = None;
        Ok(Box::new(SqliteSession::open_with_options(path, &options)?))
    }

    /// 运行期切换只读（对应 C# `SuspendReadOnly` / `ResumeReadOnly`）。
    ///
    /// 只影响**后续** `open_session()`；已取出的会话保持创建时的保护状态。
    pub fn set_readonly(&self, value: bool) {
        self.readonly.store(value, Ordering::Relaxed);
    }

    /// 挂载只读副本（对应 C# `DAL.Reads`；读操作轮询分流）。
    ///
    /// 典型来源是连接名约定 `X.readonly` / `X.readonly.rd0..`（见
    /// [`open_replicas_from_file`](Self::open_replicas_from_file)）。
    pub fn attach_read_replicas(&self, replicas: Vec<Arc<Dal>>) {
        let has = !replicas.is_empty();
        // 先发布副本列表，再置标志（读路径先查标志）
        *self
            .read_replicas
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Arc::new(replicas);
        self.has_replicas.store(has, Ordering::Release);
    }

    /// 当前只读副本（**每次调用分配一个 `Vec`**；热路径请用 [`Dal::read_replicas_arc`]）。
    pub fn read_replicas(&self) -> Vec<Arc<Dal>> {
        self.read_replicas_arc().as_ref().clone()
    }

    /// 当前只读副本快照（`Arc` 共享，零拷贝；读路径内部使用）。
    pub fn read_replicas_arc(&self) -> Arc<Vec<Arc<Dal>>> {
        self.read_replicas
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 是否有可用副本。
    pub fn has_read_replicas(&self) -> bool {
        self.has_replicas.load(Ordering::Acquire)
    }

    /// 读写分离策略快照（忽略表 + 当前开关）。
    pub fn read_write_strategy(&self) -> ReadWriteStrategy {
        self.rw_strategy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
    }

    /// 设置忽略表（这些表的读操作强制走主库）。
    pub fn set_ignore_tables(&self, tables: &[&str]) {
        let mut guard = self.rw_strategy.write().unwrap_or_else(|e| e.into_inner());
        *guard = guard.snapshot().ignore_tables(tables);
        drop(guard);
        self.refresh_rw_needs_check();
    }

    /// 当前忽略表（小写）。
    pub fn ignored_tables(&self) -> Vec<String> {
        self.rw_strategy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .ignored_tables()
            .into_iter()
            .map(str::to_string)
            .collect()
    }

    /// 全局切主库（`true`）或恢复读写分离（`false`）。
    pub fn set_primary_only(&self, value: bool) {
        self.rw_strategy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .set_primary_only(value);
        self.refresh_rw_needs_check();
    }

    /// 是否已全局切主库。
    pub fn is_primary_only(&self) -> bool {
        self.rw_strategy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_primary_only()
    }

    /// 取只读会话（对应 C# `ReadWriteStrategy.TryGet`）。
    ///
    /// - 有副本：按轮询分配（与 C# 的 `Interlocked.Increment % count` 一致）；
    /// - 无副本：回退主库（业务无需关心是否配置了从库）。
    ///
    /// 只读查询应该用本方法；写入必须用 [`open_session`](Self::open_session)。
    pub fn read_session(&self) -> Result<Box<dyn SqlSession>> {
        // 常见情形（未配从库）：一个原子读即回主库，不取锁、不分配
        if !self.has_replicas.load(Ordering::Acquire) {
            return self.open_session();
        }
        let replicas = self.read_replicas_arc();
        if replicas.is_empty() {
            return self.open_session();
        }
        let index = self.read_cursor.fetch_add(1, Ordering::Relaxed) % replicas.len();
        match replicas[index].open_session() {
            Ok(session) => Ok(session),
            // 副本不可用不阻断业务：退回主库（可用性优先，与只读场景语义兼容）
            Err(_) => self.open_session(),
        }
    }

    /// 按表名策略取只读会话：命中忽略表或全局切主库时走主库。
    pub fn read_session_for(&self, table: &str) -> Result<Box<dyn SqlSession>> {
        // 常见情形（无忽略表、未切主库）：直接进读路径，不碰策略锁
        if !self.rw_needs_check.load(Ordering::Acquire) || self.allows_replica(table) {
            return self.read_session();
        }
        self.open_session()
    }

    /// 指定表是否允许走从库（内部使用）。
    fn allows_replica(&self, table: &str) -> bool {
        self.rw_strategy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .allows_replica(table)
    }

    /// 重算并发布「读写分离是否需要判定」标志（配置变更后调用）。
    fn refresh_rw_needs_check(&self) {
        let needs = self
            .rw_strategy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .needs_check();
        self.rw_needs_check.store(needs, Ordering::Release);
    }

    /// 从 `Config/Database.toml` 按 C# 连接名约定创建副本集合。
    ///
    /// 约定（与 DH.NCode `DAL.cs` 一致）：主连接名 `X` 对应
    /// `X.readonly`（单副本）或 `X.readonly.rd0` / `.rd1`（多副本）。
    /// 未配置任何副本时返回空集合（不影响主库使用）。
    #[cfg(feature = "database")]
    pub fn read_replicas_from_file(
        file: &crate::database::DatabaseFile,
        base: &std::path::Path,
        conn_name: &str,
    ) -> Result<Vec<Arc<Dal>>> {
        let mut names = Vec::new();
        let single = format!("{conn_name}.readonly");
        if file.connections.contains_key(&single) {
            names.push(single);
        } else {
            for i in 0..32 {
                let name = format!("{conn_name}.readonly.rd{i}");
                if file.connections.contains_key(&name) {
                    names.push(name);
                }
            }
        }
        let mut replicas = Vec::with_capacity(names.len());
        for name in names {
            // 副本连接串不完整时忽略该副本（主库仍可用），不阻断启动
            let Ok(conn) = file.resolve_connection(base, &name) else {
                continue;
            };
            replicas.push(Arc::new(Dal::open(&conn)?));
        }
        Ok(replicas)
    }

    /// 取（或懒创建）会话池。
    fn session_pool(&self) -> Arc<SessionPool> {
        self.pool
            .get_or_init(|| {
                let kind = self.kind;
                let conn_str = self.conn_str.clone();
                let factory: crate::pool::SessionFactory =
                    Arc::new(move || create_session(kind, &conn_str));
                let (options, prewarm) = pool_options_from(&self.conn_str);
                let pool = Arc::new(SessionPool::new(options, factory));
                // `PoolMinSize>0` 时在首次建池就预热（失败静默：连接不可用时不阻断 Dal 创建）
                if prewarm > 0 {
                    pool.prewarm(prewarm);
                }
                pool
            })
            .clone()
    }

    /// 预热连接池：预建 `count` 个连接放入空闲池，返回成功数。
    ///
    /// 建连要「TCP + 认证 + 会话初始化」约 3~4 次往返（MySQL 本地回环 ≈ 300~400 µs）；
    /// 建议服务启动时调用，避免首批并发请求各自承担这笔成本。
    pub fn warmup_pool(&self, count: usize) -> usize {
        if !self.pooling_enabled() {
            return 0;
        }
        self.session_pool().prewarm(count)
    }

    /// 连接池统计（未启用池时返回缺省值）。
    pub fn pool_stats(&self) -> PoolStats {
        self.pool.get().map(|p| p.stats()).unwrap_or_default()
    }

    /// 清空连接池（关闭全部空闲连接；`Dal` 仍可继续使用）。
    ///
    /// 删除/移动 SQLite 数据库文件前可先调用，确保文件句柄已释放。
    pub fn clear_pool(&self) {
        if let Some(pool) = self.pool.get() {
            pool.clear();
        }
    }

    /// 是否启用连接池（连接串 `Pooling` 键，默认 true）。
    pub fn pooling_enabled(&self) -> bool {
        self.pool_enabled
    }

    /// 获取表操作句柄。
    pub fn table(&self, name: &str) -> Result<TableRef<'_>> {
        let table = self
            .dal_table_meta(name)
            .ok_or_else(|| Error::Model(format!("模型中不存在表/实体 {name}")))?;
        Ok(TableRef {
            dal: self,
            table,
            table_name: None,
            shard: self.shard_spec_of(table),
        })
    }

    /// 表的时间分表规格（`None` = 不分表）。
    ///
    /// 模型解析期算一次并缓存（表名 → 规格）；非分表表命中空表，仅一次 HashMap 查找。
    fn shard_spec_of(&self, table: &TableMeta) -> Option<Arc<crate::model::ShardSpec>> {
        let specs = self.shard_specs.get_or_init(|| {
            let mut map: HashMap<String, Arc<crate::model::ShardSpec>> = HashMap::new();
            let Some(model) = self.model.as_ref() else {
                return map;
            };
            for item in &model.tables {
                if let Some(spec) = item.shard_spec() {
                    map.insert(item.name.clone(), Arc::new(spec));
                }
            }
            map
        });
        specs.get(&table.name).cloned()
    }

    /// 按实体名/物理表名取表定义（**走表名索引**，O(1)）。
    ///
    /// 快路径用**原名精确匹配**（生成代码传入的都是模型里的字面量，零分配）；
    /// 未命中时才做小写化再查（兼容大小写不一致/外部调用）。
    pub(crate) fn dal_table_meta(&self, name: &str) -> Option<&TableMeta> {
        let model = self.model.as_ref()?;
        let index = self.table_index().ok()?;
        if let Some(i) = index.get(name) {
            return model.tables.get(*i);
        }
        index
            .get(&name.to_ascii_lowercase())
            .and_then(|i| model.tables.get(*i))
    }

    /// 获取表操作句柄（**指定物理表名**）：列元数据仍取模型定义，SQL 操作落到指定表。
    ///
    /// 用于分表场景（如 `Log2` → `Log2_20260927`，见 [`crate::shards`]）与手工别名表操作；
    /// 不会自动建表，分表建表用 [`Dal::ensure_shard_table`]。
    pub fn table_as(&self, name: &str, table_name: &str) -> Result<TableRef<'_>> {
        let mut handle = self.table(name)?;
        handle.table_name = Some(table_name.to_string());
        // 显式指定物理表 = 调用方已自行路由（分表引擎内部走这里），**不再自动分表**（防递归）
        handle.shard = None;
        Ok(handle)
    }

    /// 表级 `ConnName` 解析出的目标连接（对应 C# `Meta.ConnName`；`None` = 与当前连接相同）。
    ///
    /// 规则见 [`crate::shards::resolve_table_dal`]：已注册连接直接复用，未注册则按 C#
    /// `DAL.Init` 规则自动创建 `{自动目录}/{连接名}.db`（SQLite）并缓存。
    pub fn table_conn_dal(&self, name: &str) -> Result<Option<Arc<Dal>>> {
        let table = self
            .dal_table_meta(name)
            .ok_or_else(|| Error::Model(format!("模型中不存在表/实体 {name}")))?;
        let base_conn = self.model.as_ref().and_then(|m| m.options.conn_name());
        crate::shards::resolve_table_dal(table.conn_name.as_deref(), base_conn, self)
    }

    /// 在「表级 `ConnName` 解析出的连接」上打开会话并执行闭包（自动分库路由）。
    ///
    /// 这是 C# `Entity`（`Meta.ConnName` 隐式选连接）在本库（会话显式）下的等价入口：
    ///
    /// ```no_run
    /// # use pek_rcode::{Dal, DbValue, Query};
    /// # fn demo(dal: &Dal) -> pek_rcode::Result<()> {
    /// // 表在模型里配了 ConnName="IoTData"：自动落到 IoTData 连接（未注册则 Data/IoTData.db）
    /// dal.with_table_session("StandardData", |_dal, table, session| {
    ///     table.insert(session, &[("Name", DbValue::from("x"))])?;
    ///     let _rows = table.query(session, &Query::new().column("Id"))?;
    ///     Ok(())
    /// })?;
    /// # Ok(()) }
    /// ```
    pub fn with_table_session<R, F>(&self, name: &str, f: F) -> Result<R>
    where
        F: FnOnce(&Dal, TableRef<'_>, &mut dyn SqlSession) -> Result<R>,
    {
        let target = self.table_conn_dal(name)?;
        let dal: &Dal = target.as_deref().unwrap_or(self);
        let table = dal.table(name)?;
        let mut session = dal.open_session()?;
        f(dal, table, session.as_mut())
    }

    /// 确保分表物理表存在，并**与模型对齐结构**：缺表建表；已存在的分表按模型补齐缺失的列、
    /// 对齐索引（单表 DDL 与 `sync_schema` 一致，同一个 [`Dal::sync_one_table`] 实现）。
    ///
    /// 对齐 C# `EntitySession.CheckTable` → `dal.SetTables` 的"新表名自动建表"行为，并补一个
    /// 缺口：**按天分表（`DeviceData_yyyyMMdd`）不在模型表里**，`sync_schema` 永远不会碰它们；
    /// 模型新增列（如多租户的 `TenantId`）后，旧版建出的分表会一直缺列 → 写入直接报
    /// `Unknown column`（2026-12-24 线上：升级重启后当天分表是旧版建的 → 数据全落 spool）。
    ///
    /// 迁移档位口径不变：
    /// - `Off` / 只读档（`ReadOnly`）→ 返回 `false` 不做任何事；
    /// - `On` / `Full` → 缺表建表（返回 `true`）；已存在则按模型对齐缺列/索引（返回 `false`）。
    ///
    /// 对齐只在**本进程首次见到该分表**时做一次（记入 `shard_aligned`）：写入热路径每条都会
    /// 调本函数，逐次查列/索引太贵；分表被外部删掉后由 `table_exists` 兜底重新建。
    pub fn ensure_shard_table(&self, name: &str, table_name: &str) -> Result<bool> {
        let model = self
            .model
            .as_ref()
            .ok_or_else(|| Error::Model("尚未加载数据模型，无法创建分表".into()))?;
        // 视图不存在"分表建表"语义（对齐 C#：视图跳过结构迁移）
        if model.table(name).is_some_and(|t| t.is_view) {
            return Ok(false);
        }
        let table = model
            .table(name)
            .ok_or_else(|| Error::Model(format!("模型中不存在表/实体 {name}")))?;

        // 时序/文档库无建表 DDL（写入时自动创建）
        if !self.kind.supports_ddl() {
            return Ok(false);
        }

        let mode = self.migration.tighten(table.migration);
        if mode == Migration::Off || mode.is_readonly() {
            return Ok(false);
        }

        // 克隆表元数据并替换物理表名（对应 C# `table.Clone()` + `TableName = name`）
        let mut cloned = table.clone();
        cloned.table_name = table_name.to_string();

        let key = table_name.to_ascii_lowercase();
        let aligned = self
            .shard_aligned
            .read()
            .map(|g| g.contains(&key))
            .unwrap_or(false);
        let mut session = self.open_session()?;
        if aligned && session.table_exists(table_name)? {
            return Ok(false);
        }
        // 缺表 → 建表；已存在的分表（旧版建的不含新列 / 被外部删过重建）→ 按模型补齐缺列与索引。
        // 两条路走同一实现（`sync_one_table`：建表 / 补列 / 索引对齐 / 序列），不再各写一份。
        let mut report = SchemaReport {
            mode,
            ..Default::default()
        };
        self.sync_one_table(&mut *session, &cloned, mode, &mut report)?;
        self.shard_aligned
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key);
        Ok(report
            .created_tables
            .iter()
            .any(|t| t.eq_ignore_ascii_case(table_name)))
    }

    /// 按模型同步数据库结构（建表 / 补列 / 补索引 / 放宽列长度与精度；`Full` 档含修改与删除），
    /// 返回本次变更清单。
    ///
    /// 列的结构差异**只有一套判定与执行**：判定见 `classify_column_change`（类型 / 长度 / 精度，
    /// 命中即返回），执行见 [`Dal::apply_column_changes`]（按档位与安全边界统一处理）；
    /// 索引同样只有一套（`sync_table_indexes`，与 [`Dal::sync_indexes`] 共用）。
    ///
    /// 档位语义（与 DH.NCode 的 [`Migration`] 一致）：
    /// - `Off`：跳过（返回空报告）
    /// - `ReadOnly`：只检查、不执行；将 DDL 收集到 [`SchemaReport::pending_sql`] 供人工执行
    /// - `On`（缺省）：创建类（建表 / 补列 / 补索引）+ **列长度/精度放宽**
    ///   （如 `varchar(20)`→`varchar(50)`、`datetime`→`datetime(3)`；不缩窄、不改类型、不删除）
    /// - `Full`：在 `On` 基础上允许修改列类型与长度/精度（含缩窄）、删除多余列/索引
    ///   （**删除类动作仅此档允许**）
    ///
    /// 安全边界：自动改列时保留库端现状（可空性 / 自增）；MySQL 上该列若有 `DEFAULT` 则**不自动执行**
    /// （`MODIFY COLUMN` 会丢默认值与 `ON UPDATE`），改在 `notes` 里给出可直接执行的 SQL。
    ///
    /// 表级档位（`<Table Migration="...">`）只能收紧、不能放大：生效档 = `min(表级, 全局)`。
    ///
    /// **network 连接默认不建表/改表**（对齐 C# `NetworkMetaData.OnSetTables` 空实现）；
    /// 由驱动组件分发的**自有远端库**（本机 dbserver 驱动宿主）请用
    /// [`Dal::sync_schema_including_network`] 显式启用。
    pub fn sync_schema(&self) -> Result<SchemaReport> {
        self.sync_schema_for(None, true, false)
    }

    /// 同 [`Dal::sync_schema`]，但**只处理属于指定连接的表**（多库模型的正确建库方式）。
    ///
    /// 表归属规则（对齐 C# `TableItem.ConnName` → `Meta.ConnName`）：
    /// - 表上配了 `ConnName` → 只归该连接；
    /// - 表上没配 → 归**模型级** `<Option><ConnName>`。
    ///
    /// `conn_name`：当前 `Dal` 对应的连接名（如 `Databases::store` 传入的那个）。
    /// 传 `None` 时**不按连接过滤**（把所有表都建在当前连接上）—— 这是早期行为，仅为兼容保留；
    /// 多库模型必须传连接名，否则会把别的库的表也建到本库。
    ///
    /// 注意：若调用方不确定「本连接是否就是模型级连接」（旧配置里连接名可能与模型不一致），
    /// 用 [`Dal::sync_schema_for`] 显式指定 `include_model_level`，避免一张表都不建。
    pub fn sync_schema_named(&self, conn_name: Option<&str>) -> Result<SchemaReport> {
        self.sync_schema_for(conn_name, true, false)
    }

    /// 精确版结构同步：显式指定「是否在本连接建**没有表级 ConnName** 的表」。
    ///
    /// - `conn_name = None`：不按连接过滤（旧行为）。
    /// - `conn_name = Some(c)`：表级 `ConnName` 必须等于 `c` 才建；
    ///   表级为空的表仅在 `include_model_level = true` 时建。
    /// - `include_network`：是否对 network 连接也执行（见 [`Dal::sync_schema_including_network`]）。
    ///
    /// `conn_name`：连接名。
    /// `include_model_level`：是否处理「表级 `ConnName` 为空」的表（它们归属模型级 `ConnName`）。
    /// `include_network`：是否处理 network 连接。
    pub fn sync_schema_for(
        &self,
        conn_name: Option<&str>,
        include_model_level: bool,
        include_network: bool,
    ) -> Result<SchemaReport> {
        match conn_name {
            Some(c) => self.sync_schema_inner(Some(&[c]), include_model_level, include_network),
            None => self.sync_schema_inner(None, include_model_level, include_network),
        }
    }

    /// 同 [`Dal::sync_schema_for`]，但本 `Dal` 代表**同一物理库上的多个连接名**。
    ///
    /// 专为 C# 的 `MapTo=` 别名而设：`DH = "MapTo=Pek"` 时两者指向同一个库，
    /// 而模型里 `DH_UserEx` 等表的表级 `ConnName` 写的是 `DH` —— 只传最终名 `Pek`
    /// 会把它们全部跳过（真实缺陷：`Pek.db` 里没有 `DH_UserEx`）。
    ///
    /// `conn_names`：别名链上的全部连接名（`DatabaseFile::map_to_chain` 的结果）；
    /// 表级 `ConnName` 命中**任一个**即视为本连接的表（大小写不敏感）。空列表 = 不按连接过滤。
    /// `include_model_level`：是否处理「表级 `ConnName` 为空」的表（它们归属模型级 `ConnName`）。
    /// `include_network`：是否处理 network 连接。
    pub fn sync_schema_for_any(
        &self,
        conn_names: &[&str],
        include_model_level: bool,
        include_network: bool,
    ) -> Result<SchemaReport> {
        self.sync_schema_inner(Some(conn_names), include_model_level, include_network)
    }

    /// 同 [`Dal::sync_schema_including_network`]，但只处理属于指定连接的表。
    ///
    /// `conn_name`：当前 `Dal` 对应的连接名（`None` = 不按连接过滤）。
    pub fn sync_schema_named_including_network(
        &self,
        conn_name: Option<&str>,
    ) -> Result<SchemaReport> {
        match conn_name {
            Some(c) => self.sync_schema_inner(Some(&[c]), true, true),
            None => self.sync_schema_inner(None, true, true),
        }
    }

    /// 同 [`Dal::sync_schema`]，但**对 network 连接也执行**结构同步（建表 / 补列 / 补索引）。
    ///
    /// 适用场景：`provider=network`（驱动组件自举的 dbserver 宿主）接入**全新空库**时
    /// 自动建表，对齐原生连接的 `SyncSchema` 行为；远端为共享/他人维护的数据库时请勿使用。
    pub fn sync_schema_including_network(&self) -> Result<SchemaReport> {
        self.sync_schema_inner(None, true, true)
    }

    /// **只同步索引**（不改表、不改列，只按模型补/升级索引）。
    ///
    /// 设计目的：索引变更属于**低风险、可自动**的结构项（不改数据、不动列），
    /// 不应要求上线时关掉整个 `sync_schema` 再手工执行 DDL。消费方可以在
    /// `sync_schema = false` 的常规部署里单独调用它，让「新增索引 / 普通索引→唯一索引」
    /// 随服务启动自动生效。
    ///
    /// 行为（对齐 [`Dal::sync_schema`] 的 `On` 档语义）：
    /// - 表不存在 → **跳过**（交给 `sync_schema` 建表，避免这里误建空表）；
    /// - 索引缺失 → `CREATE INDEX`；
    /// - 模型要唯一、库里同列只有普通索引 → 先 `DROP` 同名索引再 `CREATE UNIQUE INDEX`；
    /// - 库里唯一、模型写普通 → **不降级**（避免悄悄丢约束）；
    /// - 多余索引 → **不删除**（删除属 `Full` 档，且可能影响其它查询）。
    ///
    /// # 返回值
    /// 结构报告（`added_indexes` / `dropped_indexes` 为本轮变更项；`pending_sql` 在只读档下给出脚本）。
    pub fn sync_indexes(&self) -> Result<SchemaReport> {
        let mut report = SchemaReport {
            mode: Migration::On,
            ..Default::default()
        };
        let Some(model) = self.model.as_ref() else {
            report.notes.push("尚未加载数据模型，跳过索引同步".into());
            return Ok(report);
        };
        if !self.kind.supports_ddl() || !crate::catalog::supports_index_catalog(self.kind) {
            report
                .notes
                .push(format!("{:?} 不支持索引目录，跳过索引同步", self.kind));
            return Ok(report);
        }
        let mut session = self.open_session()?;
        let db_tables = match crate::catalog::read_tables(session.as_mut(), self.kind, None) {
            Ok(tables) => tables,
            Err(Error::Unsupported(_)) => {
                report.notes.push("索引目录不可用，跳过索引同步".into());
                return Ok(report);
            }
            Err(e) => return Err(e),
        };

        for table in &model.tables {
            let table_name = table.effective_table_name();
            // 表还不存在：由 sync_schema 建表时一并建索引
            if !db_tables
                .iter()
                .any(|t| t.name.eq_ignore_ascii_case(table_name))
            {
                continue;
            }
            self.sync_table_indexes(
                session.as_mut(),
                table,
                table_name,
                Migration::On,
                &mut report,
            )?;
        }
        Ok(report)
    }

    /// **已存在表的索引对齐（唯一实现）**：补缺失 / 普通→唯一升级 / 清理多余。
    ///
    /// [`Dal::sync_schema_inner`] 与 [`Dal::sync_indexes`] 共用它——两处以前各写了一份，
    /// 容易出现“一边加了清理、另一边没加”的口径漂移。
    ///
    /// 口径：
    /// - 同列且同序视为已存在（忽略命名差异）；**额外比较 `unique`**：模型要唯一而库里同列只是普通索引
    ///   → 先删同名再建唯一（否则 `Unique=True` 改了模型也会静默跳过）；反向不降级；
    /// - 清理多余索引：模型里没有该列组合、或同列已有唯一索引而残留普通索引 → 删除；
    ///   主键/系统索引（`sqlite_autoindex*`、`*_pkey` 等）跳过；
    /// - 索引增删不改数据，**宽度档位（`On`）即执行**，只读档收集到 `pending_sql`；
    /// - 目录不可用（`Unsupported`）→ 静默跳过，不阻断结构同步。
    ///
    /// # 参数
    /// - `session`：当前会话
    /// - `table`：模型表
    /// - `table_name`：物理表名（表已在库中存在）
    /// - `mode`：该表生效档位（由调用方按全局/表级收紧后传入）
    /// - `report`：结构报告（累计补/删索引）
    fn sync_table_indexes(
        &self,
        session: &mut dyn SqlSession,
        table: &TableMeta,
        table_name: &str,
        mode: Migration,
        report: &mut SchemaReport,
    ) -> Result<()> {
        let existing = match crate::catalog::read_indexes(session, self.kind, table_name) {
            Ok(indexes) => indexes,
            // 目录不可用：跳过索引补齐（不阻断结构同步）
            Err(Error::Unsupported(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        for idx in &table.indexes {
            // 表达式索引（JSON 函数/多值索引）：`columns` 为空，库里也读不回表达式
            // （`information_schema.STATISTICS.COLUMN_NAME` 为 NULL），只能按**索引名**判存在
            if idx.expression.is_some() {
                let want_name = self.kind.index_name(table, idx);
                if existing
                    .iter()
                    .any(|e| e.name.eq_ignore_ascii_case(&want_name))
                {
                    continue;
                }
                if let Some(sql) = self.kind.create_index_sql(table, idx) {
                    self.exec_ddl(session, mode, report, &sql)?;
                    report
                        .added_indexes
                        .push((table_name.to_string(), want_name));
                }
                continue;
            }
            if idx.columns.is_empty() {
                continue;
            }
            let want_name = self.kind.index_name(table, idx);
            // wodenbase 扩展索引（全文 / 向量 / 部分索引）：语义不止「同列」，按**名字 + 方法**判存在；
            // 同名但方法（或是否有部分谓词）不同 → 先删再建。
            if idx.method != crate::model::IndexMethod::BTree || idx.where_clause.is_some() {
                let same_name = existing
                    .iter()
                    .find(|e| e.name.eq_ignore_ascii_case(&want_name));
                if let Some(e) = same_name
                    && e.method == idx.method
                    && e.where_clause.is_some() == idx.where_clause.is_some()
                {
                    continue;
                }
                if let Some(e) = same_name
                    && let Some(drop_sql) = self.kind.drop_index_sql(&e.name, Some(table_name))
                {
                    self.exec_ddl(session, mode, report, &drop_sql)?;
                    report
                        .dropped_indexes
                        .push((table_name.to_string(), e.name.clone()));
                }
                if let Some(sql) = self.kind.create_index_sql(table, idx) {
                    self.exec_ddl(session, mode, report, &sql)?;
                    report.added_indexes.push((table_name.to_string(), want_name));
                }
                continue;
            }
            let unique_exists = existing.iter().any(|e| {
                e.method == crate::model::IndexMethod::BTree
                    && e.unique
                    && same_index(&e.columns, &idx.columns)
            });
            if unique_exists
                || (!idx.unique
                    && existing.iter().any(|e| {
                        e.method == crate::model::IndexMethod::BTree
                            && same_index(&e.columns, &idx.columns)
                    }))
            {
                // 已有同列唯一索引；或模型不要求唯一而库里已有同列索引（不降级）
                continue;
            }
            // 模型要求唯一但库里只有同列普通索引 → 同名时先删再建
            let mut dropped_plain: Option<String> = None;
            if idx.unique
                && let Some(plain) = existing.iter().find(|e| {
                    e.method == crate::model::IndexMethod::BTree
                        && !e.unique
                        && same_index(&e.columns, &idx.columns)
                        && e.name.eq_ignore_ascii_case(&want_name)
                })
                && let Some(drop_sql) = self.kind.drop_index_sql(&plain.name, Some(table_name))
            {
                self.exec_ddl(session, mode, report, &drop_sql)?;
                if mode.is_readonly() {
                    // 只读档：两条都会进 pending_sql，按"计划"如实记录
                    report
                        .dropped_indexes
                        .push((table_name.to_string(), plain.name.clone()));
                } else {
                    // 已真实删除：先记住名字，等唯一索引**建成功**再计入报告；
                    // 建失败会按原名恢复，净结果等于没动（报告里也不该出现“删除”）。
                    dropped_plain = Some(plain.name.clone());
                }
            }
            if let Some(sql) = self.kind.create_index_sql(table, idx) {
                let mut result = self.exec_ddl(session, mode, report, &sql);
                // MySQL 1071：`COMPACT`/`REDUNDANT` 行格式的索引键上限只有 767 字节
                // （utf8mb4 下 `varchar(200)` 就占 800 字节，再叠一列必然超限）。
                // 索引增删本属低风险结构项，不该让运维手工执行 DDL：先把行格式放开成
                // `DYNAMIC`（无损、不动数据）再重试一次；服务端不支持时按原错误交人工。
                if let Err(e) = &result
                    && is_key_length_exceeded(e)
                    && relax_row_format_on(self.kind, session, table_name)
                {
                    result = self.exec_ddl(session, mode, report, &sql);
                }
                match result {
                    Ok(()) => {
                        report
                            .added_indexes
                            .push((table_name.to_string(), want_name));
                        if let Some(old_name) = dropped_plain {
                            report
                                .dropped_indexes
                                .push((table_name.to_string(), old_name));
                        }
                    }
                    Err(e) => {
                        // 唯一索引建不了（典型：历史数据有重复 → MySQL `ERROR 1062`）：
                        // 把刚删掉的普通索引**按原名补回**，不让表比同步前更糟；
                        // 错误照常抛给调用方（记为 notes / 启动告警，等数据清理后再升级）。
                        if let Some(old_name) = dropped_plain {
                            let mut plain = idx.clone();
                            plain.unique = false;
                            plain.name = Some(old_name.clone());
                            if let Some(restore) = self.kind.create_index_sql(table, &plain)
                                && self.exec_ddl(session, mode, report, &restore).is_ok()
                            {
                                report.notes.push(format!(
                                    "{table_name}：唯一索引 {want_name} 建不了（数据不满足唯一约束），\
                                     已恢复普通索引 {old_name}；清理重复值后重启会再尝试升级"
                                ));
                            }
                        }
                        return Err(e);
                    }
                }
            }
        }
        // 清理多余索引：模型里没有该列组合，或同列已有唯一索引而残留普通索引（冗余）
        for e in &existing {
            if is_primary_index_name(&e.name) {
                continue;
            }
            // 表达式索引（`COLUMN_NAME` 为 NULL）读不回表达式，无法判断是否多余 → 保守不删
            if e.columns.is_empty() {
                continue;
            }
            let in_model = table
                .indexes
                .iter()
                .any(|idx| idx.method == e.method && same_index(&idx.columns, &e.columns));
            let redundant = e.method == crate::model::IndexMethod::BTree
                && !e.unique
                && existing.iter().any(|o| {
                    o.method == crate::model::IndexMethod::BTree
                        && o.unique
                        && same_index(&o.columns, &e.columns)
                });
            if in_model && !redundant {
                continue;
            }
            if let Some(sql) = self.kind.drop_index_sql(&e.name, Some(table_name)) {
                self.exec_ddl(session, mode, report, &sql)?;
                report
                    .dropped_indexes
                    .push((table_name.to_string(), e.name.clone()));
            }
        }
        Ok(())
    }

    /// 结构同步实现：`include_network = false` 时保持 C# 对齐的网络空实现。
    fn sync_schema_inner(
        &self,
        conn_names: Option<&[&str]>,
        include_model_level: bool,
        include_network: bool,
    ) -> Result<SchemaReport> {
        let model = self
            .model
            .as_ref()
            .ok_or_else(|| Error::Model("尚未加载数据模型，无法同步结构".into()))?;

        let mut report = SchemaReport {
            mode: self.migration,
            ..Default::default()
        };

        // 时序/文档库无建表 DDL（measurement/collection 写入时自动创建）
        if !self.kind.supports_ddl() {
            return Ok(report);
        }

        // 网络库默认不在本端建表/改表（对齐 C# `NetworkMetaData.OnSetTables` 空实现：远端结构由远端维护）；
        // 自有远端库（dbserver 驱动宿主 + 空库初始化）经 sync_schema_including_network 显式放行
        if !include_network && crate::network::is_network(&self.conn_str) {
            return Ok(report);
        }

        // Off：完全跳过结构检查（对齐 C# `SetTables`：mode == Off 直接返回）
        if self.migration == Migration::Off {
            return Ok(report);
        }

        let mut session = self.open_session()?;

        // 多库模型：只建「属于本连接」的表（表级 `ConnName` 优先，没有则归模型级 `ConnName`）。
        // 不区分就会把别的连接的表也建到本库，而目标连接的库里反而一张表都没有
        // （`connname_routing` 用例过去只能靠调用方手动 `target.sync_schema()` 绕过）。
        // 别名（`DH = MapTo=Pek`）传的是**整条链**：`DH` 的表也要建到这个库里。
        let mine: Vec<&str> = conn_names
            .map(|list| {
                list.iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        for table in &model.tables {
            if !mine.is_empty() {
                let table_conn = table
                    .conn_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let belongs = match table_conn {
                    Some(conn) => mine.iter().any(|m| conn.eq_ignore_ascii_case(m)),
                    // 表级未配 → 归模型级连接；是否在本连接建，由调用方判定
                    None => include_model_level,
                };
                if !belongs {
                    continue;
                }
            }
            // 视图不参与结构迁移（对齐 C# `EntitySession` 的 `if (DataTable.IsView) return`）
            if table.is_view {
                continue;
            }
            // 表级收紧：只能比全局更保守（对应 XCode ResolveMigration）
            let mode = self.migration.tighten(table.migration);
            if mode == Migration::Off {
                continue;
            }

            let table_name = table.effective_table_name();

            // 单表失败**不中断整轮**：数据类错误（唯一索引撞重复值 ERROR 1062、
            // 超宽列 ERROR 1118 等）只影响这一张表，其余缺表/缺列仍必须建出来。
            // 2026-11-25 现场：模型要求 `Device.Mac` 唯一，线上有重复值 → 建唯一索引报 1062,
            // 整轮中断，后面的 `Hlk_DeviceMigration(Cfg)` 永远建不出来（C# 版能自动建表）。
            if let Err(e) = self.sync_one_table(&mut *session, table, mode, &mut report) {
                report.notes.push(format!(
                    "表 {table_name} 结构未同步（已跳过该表，其余表继续）：{e}"
                ));
            }
        }

        // 先归还本轮的会话，后面的比对/对齐会各开一次（顺序执行，连接池可复用同一物理连接）
        drop(session);

        // 列结构对齐（长度 / 精度 / 类型）、删多余列索引，都从同一份 `diff` 驱动：
        // 1) `Full` 档先做删除类动作（删索引→删列，先删引用再删被引用）；
        // 2) 再统一执行列变更（放宽在 `On` 档、类型变更与缩窄在 `Full` 档）。
        if self.migration != Migration::Off {
            let diff = self.diff_schema()?;
            if self.migration == Migration::Full {
                self.apply_full_changes(&mut report, &diff)?;
            }
            self.apply_column_changes(&mut report, &diff)?;
        }

        Ok(report)
    }

    /// 同步**单张表**的结构（建表 / 补列 / 索引 / 自增序列）。
    ///
    /// 由 [`Dal::sync_schema_inner`] 按表调用；**失败由调用方记入 `notes` 后继续下一张表**，
    /// 不在这里吞错误（错误文本要能定位到具体表与 DDL）。
    ///
    /// # 参数
    /// - `session`：本轮同步复用的会话。
    /// - `table`：模型里的表定义。
    /// - `mode`：该表生效的迁移档位（已按表级收紧）。
    /// - `report`：同步报告（函数内追加新建/补列/补索引记录）。
    fn sync_one_table(
        &self,
        session: &mut dyn SqlSession,
        table: &TableMeta,
        mode: Migration,
        report: &mut SchemaReport,
    ) -> Result<()> {
        let table_name = table.effective_table_name();

        if !session.table_exists(table_name)? {
            // MySQL 单行 65535 字节预算：建表前先做可读校验（否则会得到难懂的 ERROR 1118）
            if self.kind == DatabaseKind::MySql
                && !mode.is_readonly()
                && let Some(issue) = table.mysql_row_size_issue()
            {
                return Err(Error::Model(issue));
            }
            for stmt in self.kind.create_table_sql(table) {
                self.exec_ddl(session, mode, report, &stmt)?;
            }
            report.created_tables.push(table_name.to_string());
            // SurrealDB：表是新建的，但**序列可能是上一轮遗留的**（`REMOVE TABLE` 不删序列，
            // `DEFINE SEQUENCE IF NOT EXISTS` 也不会改已有定义）→ 新建分支同样要检查 `BATCH 1` 并升级。
            // 实测（2026-12-31）：漏了这一步，ORM 端到端写入仍只有 1.8k 行/秒（原因就是遗留的 BATCH 1 序列）。
            if self.kind == DatabaseKind::SurrealDb && !mode.is_readonly() {
                self.upgrade_surreal_sequence(session, table, mode, report)?;
            }
            return Ok(());
        }

        // 已存在的表：补齐缺失的列
        let existing = session.table_columns(table_name)?;
        for col in &table.columns {
            let col_name = table.effective_column_name(col);
            if !existing.iter().any(|c| c.eq_ignore_ascii_case(col_name)) {
                // 给已有表加“超宽 varchar”极易把整行推过 MySQL 65535 字节（实际事故：
                // 16000 字符的 SiteSummary 叠加大表原有列 → ERROR 1118）。提前拒绝并给出改法。
                if self.kind == DatabaseKind::MySql
                    && !mode.is_readonly()
                    && col.is_wide_varchar()
                {
                    return Err(Error::Model(format!(
                        "新增列 {table_name}.{col_name} 的长度 {} 超过安全阈值 {} 字符：\
                         请改用 DataType=\"Text\"（MySQL→LONGTEXT）。\
                         MySQL 单行上限 65535 字节，utf8mb4 下 varchar(n) 占 4n 字节，\
                         叠加已有列会报 ERROR 1118 Row size too large。",
                        col.length,
                        crate::model::MYSQL_SAFE_VARCHAR_CHARS
                    )));
                }
                let sql = self.kind.add_column_sql(table, col);
                self.exec_ddl(session, mode, report, &sql)?;
                report
                    .added_columns
                    .push((table_name.to_string(), col_name.to_string()));
            }
        }

        // 既存表：索引对齐（补缺失 / 普通→唯一升级 / 清理多余）——与 `sync_indexes` 共用同一实现
        if crate::catalog::supports_index_catalog(self.kind) {
            self.sync_table_indexes(session, table, table_name, mode, report)?;
        }
        // 序列型自增（Oracle/DB2/Firebird/DuckDB）：补齐历史表缺失的序列
        if table.identity().is_some()
            && matches!(
                self.kind,
                DatabaseKind::Oracle
                    | DatabaseKind::Db2
                    | DatabaseKind::Firebird
                    | DatabaseKind::DuckDb
            )
        {
            self.ensure_identity_sequence(session, mode, report, table_name)?;
        }
        // SurrealDB 自增序列提速：老表的序列若还是 `BATCH 1`（每次 nextval 落一次盘），
        // 原地升级到 [`crate::dialect::SURREAL_SEQUENCE_BATCH`]（实测 2,488 → 17,593 行/秒）。
        if self.kind == DatabaseKind::SurrealDb && !mode.is_readonly() {
            self.upgrade_surreal_sequence(session, table, mode, report)?;
        }
        Ok(())
    }

    /// SurrealDB：把 `BATCH 1` 的自增序列**原地升级**到 [`crate::dialect::SURREAL_SEQUENCE_BATCH`]。
    ///
    /// 实测（`bench_seq_tune.py`，2 万行批 500）：`BATCH 1` 2,488 行/秒 → `BATCH 1000` 17,593（7.1×）。
    ///
    /// 安全约束：`DEFINE SEQUENCE OVERWRITE` **会把计数器重置回 START**（实测 nextval 返回 1、2、3
    /// → 会造成主键重复）→ 覆盖前先用 `SELECT math::max(列)` 取当前最大 Id，`START` 设为 `max + 1`
    /// （空表 = 1）。只在 `INFO FOR DB` 的 `sequences` 段确认该序列确实是 `BATCH 1` 时才动。
    fn upgrade_surreal_sequence(
        &self,
        session: &mut dyn SqlSession,
        table: &TableMeta,
        mode: Migration,
        report: &mut SchemaReport,
    ) -> Result<()> {
        let Some(identity) = table.identity() else {
            return Ok(());
        };
        let tname = table.effective_table_name();
        let cname = table.effective_column_name(identity);
        let seq = crate::dialect::surreal_identity_sequence(tname, cname);

        // `INFO FOR DB` → 只有 `sequences` 段是我们关心的（值是 JSON 文本：序列名 → DEFINE 语句）
        let info = session.query("INFO FOR DB", &[])?;
        let Some(text) = info
            .first()
            .and_then(|row| row.get_by_name("sequences"))
            .map(DbValue::to_text)
        else {
            return Ok(());
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Ok(());
        };
        let Some(definition) = parsed.get(&seq).and_then(serde_json::Value::as_str) else {
            return Ok(()); // 库里没有这个序列（不是自增表 / 还没建）→ 不动
        };
        if !surreal_sequence_batch_is_one(definition) {
            return Ok(());
        }

        // 取当前最大 Id：空表 / 全空 → 0
        let max_sql = format!(
            "SELECT math::max({}) AS m FROM {} GROUP ALL",
            self.kind.quote(cname),
            self.kind.quote(tname)
        );
        let current = session
            .query(&max_sql, &[])
            .ok()
            .and_then(|set| {
                set.first()
                    .and_then(|row| row.get_by_name("m"))
                    .and_then(DbValue::as_i64)
            })
            .unwrap_or(0);
        let start = current.max(0) + 1;
        let ddl = format!(
            "DEFINE SEQUENCE OVERWRITE {} BATCH {} START {start}",
            self.kind.quote(&seq),
            crate::dialect::SURREAL_SEQUENCE_BATCH
        );
        self.exec_ddl(session, mode, report, &ddl)?;
        report.notes.push(format!(
            "SurrealDB 序列 {seq} 由 BATCH 1 升级为 BATCH {}（START {start}）：\
             BATCH 1 每次 nextval 落盘，自增写入只有 BATCH {} 的约 1/7",
            crate::dialect::SURREAL_SEQUENCE_BATCH,
            crate::dialect::SURREAL_SEQUENCE_BATCH
        ));
        Ok(())
    }

    /// 执行（或只读收集）一条 DDL：统一 ShowSql 输出与档位处理。
    /// <param name="session">会话</param>
    /// <param name="mode">该表生效档位</param>
    /// <param name="report">同步报告</param>
    /// <param name="sql">DDL 语句</param>
    pub(crate) fn exec_ddl(
        &self,
        session: &mut dyn SqlSession,
        mode: Migration,
        report: &mut SchemaReport,
        sql: &str,
    ) -> Result<()> {
        self.log_sql(sql);
        if mode.is_readonly() {
            // 只读档：不执行，收集“将执行”的 DDL 供人工处理（对齐 C# `DDL模式[ReadOnly]，请手工创建表`）
            report.pending_sql.push(sql.to_string());
        } else {
            match session.execute_ddl(sql) {
                Ok(_) => {}
                // **幂等**：多个服务同时启动时，先到者已经完成了同一动作，后到者会收到
                // 「列/索引已存在」或「要删的对象已不存在」。目标状态已经达成，不能算失败——
                // 否则本轮后续的表/列/索引全部不再同步（2026-11-06 现场：错误从 1060/1061 变成 1091）。
                Err(e) if is_idempotent_ddl_error(&e) => {
                    report
                        .notes
                        .push(format!("跳过（目标状态已达成）：{sql}（{e}）"));
                }
                // 失败必须带上方言 SQL，否则只能靠猜（用户口径：日志要能定位到哪一条语句）
                Err(e) if is_generated_column_order_error(&e) => {
                    // MySQL 8.0.28 实测：本会话读过 `information_schema` 后再建函数索引/JSON 多值索引，
                    // 会误报 `ERROR 3107 Generated column can refer only to generated columns defined
                    // prior to it`；`COM_RESET_CONNECTION` 无效，**换一条物理连接**即成功（当前 session 仍在占用，池会新建）。
                    let mut fresh = self.open_session()?;
                    report
                        .notes
                        .push(format!("会话表定义缓存导致 3107，已换新连接重建：{sql}"));
                    fresh.execute_ddl(sql)?;
                }
                // MySQL 1089：`String` 列在模型里**没声明 Length**（被当 longtext → 索引带 `(191)` 前缀），
                // 但线上表是 C# 建的短 varchar（如 `Mac varchar(50)`）→ 前缀长度超过列长。
                // 降级：去掉 `(191)` 用整列建索引 —— 短列能成功；真是 longtext 时原 DDL 本就不会报 1089。
                Err(e) if is_prefix_key_too_long(&e) => {
                    let fallback = strip_mysql_index_prefix(sql);
                    if fallback == sql {
                        let shown: String = sql.chars().take(300).collect();
                        return Err(Error::Db(format!("{e}；DDL：{shown}")));
                    }
                    report.notes.push(format!(
                        "索引前缀超长（MySQL 1089，模型未声明长度而库里是短列），已去掉 (191) 重试：{sql}"
                    ));
                    self.log_sql(&fallback);
                    session.execute_ddl(&fallback)?;
                }
                Err(e) => {
                    // 截断而非省略：建表语句可能上百列，整条倾倒会让日志不可读
                    let shown: String = sql.chars().take(300).collect();
                    let dots = if shown.len() < sql.len() { "…" } else { "" };
                    return Err(Error::Db(format!("{e}；DDL：{shown}{dots}")));
                }
            }
        }
        Ok(())
    }

    /// **列结构对齐的唯一执行入口**：类型变更 / 字符串长度 / 精度小数位，全部走这里。
    ///
    /// 输入是 [`SchemaDiff::column_changes`]（由 [`Dal::classify_column_change`] 统一判定产出），
    /// 因此新增一类“列规格差异”只需要在判定函数里多一个分支，**不需要再写一个 apply 函数**。
    ///
    /// 执行口径（与 DH.NCode 档位语义一致）：
    /// - 放宽（长度变大 / 精度变大）→ `On` 档即执行（不丢数据、不截断）；
    /// - 缩窄、基础类型变更 → 仅 `Full` 档；
    /// - `ReadOnly` → 只收集到 `pending_sql`；
    /// - 表级档位只能收紧（`<Table Migration="...">`）。
    ///
    /// 安全边界：
    /// - 自动执行时**保留库端现状**（可空性 / 自增），不用模型值覆盖；
    /// - MySQL 上该列若有 `DEFAULT`，**不自动执行**（`MODIFY COLUMN` 会丢掉 `DEFAULT` 与
    ///   `ON UPDATE CURRENT_TIMESTAMP`，而目录读不到后者）→ 输出可直接执行的 SQL 让人确认；
    /// - 不支持直接改列的库（SQLite 等）→ `notes` 提示人工（避免动数据重建表）。
    fn apply_column_changes(&self, report: &mut SchemaReport, diff: &SchemaDiff) -> Result<()> {
        if diff.column_changes.is_empty() {
            return Ok(());
        }
        let model = self
            .model
            .as_ref()
            .ok_or_else(|| Error::Model("尚未加载数据模型，无法同步结构".into()))?;
        let mut session = self.open_session()?;
        let db_columns = self.db_column_map(session.as_mut())?;
        // MySQL 的 `EXTRA`（`on update CURRENT_TIMESTAMP` / `DEFAULT_GENERATED` / 生成列标记）
        // 不在 `ColumnInfo` 里，单独读一次；其它方言为空表。
        let mysql_extra = self.mysql_column_extra(session.as_mut());

        for change in &diff.column_changes {
            let Some(table) = model.table(&change.table) else {
                continue;
            };
            // 表级档位只能收紧：Off 的表不动
            let mode = self.migration.tighten(table.migration);
            if mode == Migration::Off {
                continue;
            }
            // 类型变更与所有缩窄：只有 Full 档允许（对齐 C# `IsColumnChanged` 的 onlyCreate 闸门）
            let full_only = change.kind == ColumnChangeKind::Type || !change.widening;
            if full_only && mode != Migration::Full {
                continue;
            }
            let Some(col) = table.column(&change.column) else {
                continue;
            };
            // MySQL 单行 65535 字节预算：放宽到超宽 varchar 与补列同样会炸行（ERROR 1118）
            if change.kind == ColumnChangeKind::Length
                && self.kind == DatabaseKind::MySql
                && !mode.is_readonly()
                && col.is_wide_varchar()
            {
                report.notes.push(format!(
                    "{} 超过 MySQL 安全阈值 {} 字符，请改用 DataType=\"Text\" 或人工调整",
                    change.label(),
                    crate::model::MYSQL_SAFE_VARCHAR_CHARS
                ));
                continue;
            }
            let db_col = db_columns.get(&(
                change.table.to_ascii_lowercase(),
                change.column.to_ascii_lowercase(),
            ));
            // MySQL 的 `MODIFY COLUMN` 会把 `DEFAULT` 与 `ON UPDATE CURRENT_TIMESTAMP` 一起丢掉，
            // 所以要从 `EXTRA` 把这两项读回来再拼进 DDL —— **有默认值不再等于「不自动执行」**。
            let extra = mysql_extra
                .get(&(
                    change.table.to_ascii_lowercase(),
                    change.column.to_ascii_lowercase(),
                ))
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            // 生成列（`VIRTUAL/STORED GENERATED`）的表达式不在目录里，改类型会破坏它 → 仍交人工
            if self.kind == DatabaseKind::MySql
                && (extra.contains("virtual generated") || extra.contains("stored generated"))
            {
                let sql = self
                    .kind
                    .alter_column_sql_keep(table, col, db_col.map(|c| c.nullable), false)
                    .unwrap_or_default();
                report.notes.push(format!(
                    "{} 未自动执行（该列是生成列，改类型会破坏生成表达式），请人工确认后执行：{sql}",
                    change.label()
                ));
                continue;
            }
            let Some(sql) = self.kind.alter_column_sql_keep_full(
                table,
                col,
                db_col.map(|c| c.nullable),
                db_col.map(|c| c.identity).unwrap_or(false),
                db_col.and_then(|c| c.default_value.as_deref()),
                // MySQL 8 的表达式默认值（CURRENT_TIMESTAMP 等）：原样拼，不加引号
                extra.contains("default_generated"),
                extra.contains("on update"),
            ) else {
                report.notes.push(format!(
                    "{} 需人工处理（该数据库不支持直接改列，如 SQLite 需重建表）",
                    change.label()
                ));
                continue;
            };
            match self.exec_ddl(&mut *session, mode, report, &sql) {
                Ok(()) => report
                    .altered_columns
                    .push((change.table.clone(), change.column.clone())),
                Err(e) => report
                    .notes
                    .push(format!("{} 执行失败（{e}）", change.label())),
            }
        }
        Ok(())
    }

    /// 读库端列目录并转成 `(表, 列) → ColumnInfo`（键小写）；目录不支持时返回空表。
    ///
    /// 用途：自动改列时保留**库端现状**（可空性/自增/默认值），而不是用模型值去覆盖。
    fn db_column_map(
        &self,
        session: &mut dyn SqlSession,
    ) -> Result<HashMap<(String, String), ColumnInfo>> {
        let mut map = HashMap::new();
        match crate::catalog::read_tables(session, self.kind, None) {
            Ok(tables) => {
                for t in tables {
                    let tname = t.name.to_ascii_lowercase();
                    for c in t.columns {
                        map.insert((tname.clone(), c.name.to_ascii_lowercase()), c);
                    }
                }
            }
            // 目录不可用：不影响“改列”，只是拿不到库端属性（退回不写可空性）
            Err(Error::Unsupported(_)) => {}
            Err(e) => return Err(e),
        }
        Ok(map)
    }

    /// MySQL：读 `information_schema.COLUMNS` 的 `EXTRA`，键同样是 `(小写表名, 小写列名)`。
    ///
    /// # 为什么单独读而不放进 `ColumnInfo`
    ///
    /// `ColumnInfo` 是所有方言共用的列目录结构，为一项**目前只有 MySQL 改列路径需要**的信息
    /// 给它加字段，要连带改十几处构造点、且是对外 `pub` 结构的破坏性变更；
    /// 这里只在「确实有列变更」时才查一次，开销可忽略，破坏面为零。
    ///
    /// 读不到的项（无权限 / 老版本无该列）一律返回空表，调用方按「没有默认值/无 on update」处理，
    /// 与旧行为一致。
    fn mysql_column_extra(
        &self,
        session: &mut dyn SqlSession,
    ) -> HashMap<(String, String), String> {
        let mut map = HashMap::new();
        if self.kind != DatabaseKind::MySql {
            return map;
        }
        let Ok(set) = session.query(
            "SELECT TABLE_NAME, COLUMN_NAME, EXTRA FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE()",
            &[],
        ) else {
            return map;
        };
        for row in &set.rows {
            let table = row
                .get(0)
                .and_then(DbValue::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let column = row
                .get(1)
                .and_then(DbValue::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let extra = row
                .get(2)
                .and_then(DbValue::as_str)
                .unwrap_or_default()
                .to_string();
            if !table.is_empty() && !column.is_empty() && !extra.is_empty() {
                map.insert((table, column), extra);
            }
        }
        map
    }

    /// `Full` 档的**删除类**动作：多余索引 + 多余列（列规格变更见 [`Dal::apply_column_changes`]）。
    ///
    /// 说明：
    /// - 表级档位收紧到 `Full` 以下的表不动（只能收紧、不能放大）
    /// - 模型外的多余表**从不自动删除**（与 XCode 相同：迁移只处理模型中声明的表）
    /// - 单条失败不中断整体（记入 [`SchemaReport::notes`]，对齐 C# `CheckAllTables` 的逐表容错）
    /// - 顺序：先删索引再删列，否则索引引用会阻止删列
    fn apply_full_changes(&self, report: &mut SchemaReport, diff: &SchemaDiff) -> Result<()> {
        let model = self
            .model
            .as_ref()
            .ok_or_else(|| Error::Model("尚未加载数据模型，无法同步结构".into()))?;
        if diff.extra_indexes.is_empty() && diff.extra_columns.is_empty() {
            return Ok(());
        }

        let mut session = self.open_session()?;

        // 该表生效档位须为 Full（表级只能收紧）
        let allowed = |tname: &str| -> bool {
            model
                .table(tname)
                .map(|t| self.migration.tighten(t.migration) == Migration::Full)
                .unwrap_or(false)
        };

        // 1) 删除多余索引（先删索引，后面才有可能删字段——对齐 XCode 的既有注释）
        for (tname, iname) in &diff.extra_indexes {
            if !allowed(tname) || is_primary_index_name(iname) {
                continue;
            }
            let Some(sql) = self.kind.drop_index_sql(iname, Some(tname)) else {
                report.notes.push(format!(
                    "{tname}.{iname}：该数据库不支持直接删除索引，请人工处理"
                ));
                continue;
            };
            match self.exec_ddl(&mut *session, Migration::Full, report, &sql) {
                Ok(()) => report.dropped_indexes.push((tname.clone(), iname.clone())),
                Err(e) => report
                    .notes
                    .push(format!("{tname}.{iname}：删除索引失败（{e}）")),
            }
        }

        // 2) 删除多余列（数据库中存在、模型未声明的列）
        for (tname, cname) in &diff.extra_columns {
            if !allowed(tname) {
                continue;
            }
            let Some(sql) = self.kind.drop_column_sql(tname, cname) else {
                report.notes.push(format!(
                    "{tname}.{cname}：该数据库不支持直接删除列，请人工处理"
                ));
                continue;
            };
            match self.exec_ddl(&mut *session, Migration::Full, report, &sql) {
                Ok(()) => report.dropped_columns.push((tname.clone(), cname.clone())),
                Err(e) => report
                    .notes
                    .push(format!("{tname}.{cname}：删除列失败（{e}）")),
            }
        }

        Ok(())
    }

    /// 字符串列长度差异判定（对齐 C# `IsColumnLengthChanged` / `IsColumnChanged`）。
    ///
    /// 返回 `(模型长度, 库长度, 是否放宽)`；无差异或无需处理时返回 `None`。
    /// - 只比较字符串列（其余类型交给 `type_mismatches`）；
    /// - 两侧都是大文本（长度 `0`/超 `LongTextLength`）→ 长度无意义，忽略；
    /// - 库侧原始类型为 `text`/`ntext`/`sysname` → 忽略（C# 同款白名单）；
    /// - `0`（不限）视为最大长度，参与比较方向判定。
    fn string_length_change(
        &self,
        col: &ColumnMeta,
        db_col: &ColumnInfo,
    ) -> Option<(i32, i32, bool)> {
        if col.data_type != crate::types::DataType::String
            || db_col.data_type != crate::types::DataType::String
        {
            return None;
        }
        // 模型侧用 XCode 生效长度（未声明 → 50，显式 Text → 0），否则
        // 「模型没写 Length」会和 C# 建的 `varchar(50)` 被判成「需要改类型」，
        // `Full` 档就会把短列改成 longtext。
        let model_len = col.effective_length();
        if model_len == db_col.length {
            return None;
        }
        let limit = self.kind.long_text_length();
        let model_big = model_len <= 0 || model_len > limit;
        let db_big = db_col.length <= 0 || db_col.length > limit;
        let db_base = db_col
            .raw_type
            .trim()
            .to_ascii_lowercase()
            .split(['(', ' '])
            .next()
            .unwrap_or("")
            .to_string();
        if (model_big && db_big) || matches!(db_base.as_str(), "ntext" | "text" | "sysname") {
            return None;
        }
        // 放宽判定与 C# 一致：仅“模型明确长度 > 库明确长度”算放宽（`On` 档就会执行）；
        // 其余（含显式 Text 的任一方向）归 `Full` 档，避免默认档误缩窄。
        let widening = model_len > 0 && db_col.length > 0 && model_len > db_col.length;
        Some((model_len, db_col.length, widening))
    }

    /// 精度/小数位差异判定（基础类型相同、仅括号参数不同）。
    ///
    /// 返回 `(模型预期类型文本, 库实际类型文本, 是否放宽)`；无差异或不归本函数处理时返回 `None`。
    /// - 只处理 `DateTime`（小数秒位数，即模型 `Scale`）与 `Decimal`（精度/小数位）；
    /// - 字符串长度走 [`Dal::string_length_change`]、基础类型不同走 `type_mismatches`，此处均不处理；
    /// - 放宽定义：`DateTime` 小数秒变大；`Decimal` 精度与小数位均不变小且至少一项变大。
    ///   放宽不丢数据（已有行原值不变，新行精度更高），因此和长度放宽一样在 `On` 档自动执行。
    fn precision_change(
        &self,
        col: &ColumnMeta,
        db_col: &ColumnInfo,
    ) -> Option<(String, String, bool)> {
        let expected = self.kind.field_type(col);
        precision_change_of(
            col.data_type,
            &expected,
            &db_col.raw_type,
            db_col.precision,
            db_col.scale,
        )
    }

    /// **列结构差异的唯一判定入口**：基础类型变更 → 字符串长度 → 精度/小数位，命中即返回。
    ///
    /// 新增一类“列规格差异”时只改这里（外加 `dialect` 的类型生成），不要再加 `apply_*` 函数：
    /// 执行侧只看 [`ColumnChangeInfo`]（种类 / 库现状 / 模型期望 / 是否放宽）。
    ///
    /// # 参数
    /// - `table`：模型表
    /// - `col`：模型列
    /// - `db_col`：库端列目录信息
    ///
    /// # 返回值
    /// 有差异时返回统一形态的变更描述；无差异（或无需处理，如两侧都是大文本）返回 `None`
    fn classify_column_change(
        &self,
        table: &TableMeta,
        col: &ColumnMeta,
        db_col: &ColumnInfo,
    ) -> Option<ColumnChangeInfo> {
        let tname = table.effective_table_name().to_string();
        let cname = table.effective_column_name(col).to_string();
        let expected = self.kind.field_type(col);
        if !same_base_type(&expected, &db_col.raw_type) {
            return Some(ColumnChangeInfo {
                table: tname,
                column: cname,
                kind: ColumnChangeKind::Type,
                expected,
                actual: db_col.raw_type.clone(),
                widening: false,
            });
        }
        if let Some((model_len, db_len, widening)) = self.string_length_change(col, db_col) {
            return Some(ColumnChangeInfo {
                table: tname,
                column: cname,
                kind: ColumnChangeKind::Length,
                expected: model_len.to_string(),
                actual: db_len.to_string(),
                widening,
            });
        }
        if let Some((expected_spec, actual_spec, widening)) = self.precision_change(col, db_col) {
            return Some(ColumnChangeInfo {
                table: tname,
                column: cname,
                kind: ColumnChangeKind::Precision,
                expected: expected_spec,
                actual: actual_spec,
                widening,
            });
        }
        None
    }

    /// 结构比对：模型 vs 数据库（只读），并生成可直接执行的 ALTER 脚本（dry-run 输出）。
    ///
    /// 对应 DH.NCode 的迁移预检：缺失的表/列/索引会生成 `CREATE TABLE`/`ADD COLUMN`/
    /// `CREATE INDEX` 语句；多余的对象与类型差异（可能涉及数据变化）**只报告不生成 DDL**。
    /// 索引以“同列且同序”判定存在性（避免与其它工具的命名差异误报）。
    pub fn diff_schema(&self) -> Result<SchemaDiff> {
        let model = self
            .model
            .as_ref()
            .ok_or_else(|| Error::Model("尚未加载数据模型，无法比对结构".into()))?;
        let mut diff = SchemaDiff::default();
        if !self.kind.supports_ddl() {
            return Ok(diff);
        }
        let mut session = self.open_session()?;

        match crate::catalog::read_tables(session.as_mut(), self.kind, None) {
            Ok(db_tables) => {
                for table in &model.tables {
                    let tname = table.effective_table_name();
                    match db_tables
                        .iter()
                        .find(|t| t.name.eq_ignore_ascii_case(tname))
                    {
                        None => {
                            diff.missing_tables.push(tname.to_string());
                            diff.alter_sql.extend(self.kind.create_table_sql(table));
                        }
                        Some(db) => {
                            // 列：缺失 / 类型差异 / 多余
                            for col in &table.columns {
                                let cname = table.effective_column_name(col);
                                match db
                                    .columns
                                    .iter()
                                    .find(|c| c.name.eq_ignore_ascii_case(cname))
                                {
                                    None => {
                                        diff.missing_columns
                                            .push((tname.to_string(), cname.to_string()));
                                        diff.alter_sql.push(self.kind.add_column_sql(table, col));
                                    }
                                    Some(db_col) => {
                                        // 列结构差异**统一在 `classify_column_change` 里判定**（类型/长度/精度），
                                        // 这里只负责落库：放宽的长度/精度进 `alter_sql`（`On` 档执行），
                                        // 类型变更与所有缩窄进 `full_sql`（`Full` 档执行）。
                                        if let Some(change) =
                                            self.classify_column_change(table, col, db_col)
                                        {
                                            let execute_now = change.widening
                                                && change.kind != ColumnChangeKind::Type;
                                            if let Some(sql) =
                                                self.kind.alter_column_sql(table, col)
                                            {
                                                if execute_now {
                                                    diff.alter_sql.push(sql);
                                                } else {
                                                    diff.full_sql.push(sql);
                                                }
                                            }
                                            // 兼容视图：三个 `*_mismatches` 仍按原口径填写（既有消费方/报告在用）
                                            match change.kind {
                                                ColumnChangeKind::Type => {
                                                    diff.type_mismatches.push(ColumnTypeMismatch {
                                                        table: change.table.clone(),
                                                        column: change.column.clone(),
                                                        expected: change.expected.clone(),
                                                        actual: change.actual.clone(),
                                                    });
                                                }
                                                ColumnChangeKind::Length => {
                                                    if let Some((model_len, db_len, widening)) =
                                                        self.string_length_change(col, db_col)
                                                    {
                                                        diff.length_mismatches.push(
                                                            ColumnLengthMismatch {
                                                                table: change.table.clone(),
                                                                column: change.column.clone(),
                                                                expected: model_len,
                                                                actual: db_len,
                                                                widening,
                                                            },
                                                        );
                                                    }
                                                }
                                                ColumnChangeKind::Precision => {
                                                    diff.precision_mismatches.push(
                                                        ColumnPrecisionMismatch {
                                                            table: change.table.clone(),
                                                            column: change.column.clone(),
                                                            expected: change.expected.clone(),
                                                            actual: change.actual.clone(),
                                                            widening: change.widening,
                                                        },
                                                    );
                                                }
                                            }
                                            diff.column_changes.push(change);
                                        }
                                    }
                                }
                            }
                            for db_col in &db.columns {
                                if table.column(&db_col.name).is_none() {
                                    // `Full` 档专用：删除类预检脚本
                                    if let Some(sql) =
                                        self.kind.drop_column_sql(tname, &db_col.name)
                                    {
                                        diff.full_sql.push(sql);
                                    }
                                    diff.extra_columns
                                        .push((tname.to_string(), db_col.name.clone()));
                                }
                            }
                            // 索引：缺失 / 多余（同列且同序视为一致；唯一性差异按"需升级"报告）
                            if crate::catalog::supports_index_catalog(self.kind) {
                                for idx in &table.indexes {
                                    // 表达式索引：库里读不到表达式（`COLUMN_NAME` 为 NULL），
                                    // 只能按**索引名**幂等比对，否则每轮都会重复 `CREATE INDEX`
                                    if idx.expression.is_some() {
                                        let want_name = self.kind.index_name(table, idx);
                                        if db
                                            .indexes
                                            .iter()
                                            .any(|e| e.name.eq_ignore_ascii_case(&want_name))
                                        {
                                            continue;
                                        }
                                        diff.missing_indexes
                                            .push((tname.to_string(), want_name));
                                        if let Some(sql) = self.kind.create_index_sql(table, idx) {
                                            diff.alter_sql.push(sql);
                                        }
                                        continue;
                                    }
                                    if idx.columns.is_empty() {
                                        continue;
                                    }
                                    let unique_exists = db.indexes.iter().any(|e| {
                                        e.method == crate::model::IndexMethod::BTree
                                            && e.unique
                                            && same_index(&e.columns, &idx.columns)
                                    });
                                    if unique_exists
                                        || (!idx.unique
                                            && db.indexes.iter().any(|e| {
                                                e.method == crate::model::IndexMethod::BTree
                                                    && same_index(&e.columns, &idx.columns)
                                            }))
                                    {
                                        continue;
                                    }
                                    // 模型要唯一、库里只有同列普通索引 → 需要先删同名再建
                                    let want_name = self.kind.index_name(table, idx);
                                    if idx.unique
                                        && let Some(existing) = db.indexes.iter().find(|e| {
                                            e.method == crate::model::IndexMethod::BTree
                                                && !e.unique
                                                && same_index(&e.columns, &idx.columns)
                                                && e.name.eq_ignore_ascii_case(&want_name)
                                        })
                                        && let Some(drop_sql) =
                                            self.kind.drop_index_sql(&existing.name, Some(tname))
                                    {
                                        diff.alter_sql.push(drop_sql);
                                    }
                                    diff.missing_indexes.push((tname.to_string(), want_name));
                                    if let Some(sql) = self.kind.create_index_sql(table, idx) {
                                        diff.alter_sql.push(sql);
                                    }
                                }
                                for e in &db.indexes {
                                    // 表达式索引读不回表达式 → 无法判断是否多余，保守不删
                                    if e.columns.is_empty() {
                                        continue;
                                    }
                                    let in_model = table
                                        .indexes
                                        .iter()
                                        .any(|idx| idx.method == e.method && same_index(&idx.columns, &e.columns));
                                    if !in_model {
                                        // `Full` 档专用：删除类预检脚本（主键/自动索引不可删）
                                        if !is_primary_index_name(&e.name)
                                            && let Some(sql) =
                                                self.kind.drop_index_sql(&e.name, Some(tname))
                                        {
                                            diff.full_sql.push(sql);
                                        }
                                        diff.extra_indexes
                                            .push((tname.to_string(), e.name.clone()));
                                    }
                                }
                            }
                        }
                    }
                }
                for db in &db_tables {
                    if model.table(&db.name).is_none() {
                        diff.extra_tables.push(db.name.clone());
                    }
                }
            }
            Err(Error::Unsupported(_)) => {
                // 目录读取未覆盖的库：退回“存在性”级比对（表/列）
                for table in &model.tables {
                    let tname = table.effective_table_name();
                    if !session.table_exists(tname)? {
                        diff.missing_tables.push(tname.to_string());
                        diff.alter_sql.extend(self.kind.create_table_sql(table));
                        continue;
                    }
                    let existing = session.table_columns(tname)?;
                    for col in &table.columns {
                        let cname = table.effective_column_name(col);
                        if !existing.iter().any(|c| c.eq_ignore_ascii_case(cname)) {
                            diff.missing_columns
                                .push((tname.to_string(), cname.to_string()));
                            diff.alter_sql.push(self.kind.add_column_sql(table, col));
                        }
                    }
                }
            }
            Err(e) => return Err(e),
        }
        Ok(diff)
    }

    /// 补齐自增序列（XCode 约定 `SEQ_{表名}`）：不存在时创建。
    ///
    /// 不同数据库的序列目录不同（Oracle/DB2 的 `USER_SEQUENCES`、Firebird 的 `RDB$GENERATORS`、
    /// DuckDB 的 `duckdb_sequences()`），统一探测两种存储大小写。
    fn ensure_identity_sequence(
        &self,
        session: &mut dyn SqlSession,
        mode: Migration,
        report: &mut SchemaReport,
        table_name: &str,
    ) -> Result<()> {
        let sequence = crate::dialect::oracle_identity_sequence(table_name);
        let (probe, create) = match self.kind {
            DatabaseKind::Oracle => (
                "SELECT COUNT(*) FROM USER_SEQUENCES WHERE SEQUENCE_NAME IN (:1, :2)".to_string(),
                format!(
                    "CREATE SEQUENCE {} START WITH 1 INCREMENT BY 1 CACHE 20",
                    self.kind.quote(&sequence)
                ),
            ),
            DatabaseKind::Db2 => (
                "SELECT COUNT(*) FROM USER_SEQUENCES WHERE SEQUENCE_NAME = ? OR SEQUENCE_NAME = ?"
                    .to_string(),
                format!("CREATE SEQUENCE {sequence} START WITH 1 INCREMENT BY 1"),
            ),
            DatabaseKind::Firebird => (
                "SELECT COUNT(*) FROM RDB$GENERATORS WHERE RDB$GENERATOR_NAME = ? OR RDB$GENERATOR_NAME = ?"
                    .to_string(),
                format!("CREATE SEQUENCE {}", self.kind.quote(&sequence)),
            ),
            DatabaseKind::DuckDb => (
                "SELECT COUNT(*) FROM duckdb_sequences() WHERE sequence_name = ? OR sequence_name = ?"
                    .to_string(),
                format!("CREATE SEQUENCE {}", self.kind.quote(&sequence)),
            ),
            _ => return Ok(()),
        };

        let set = session.query(
            &probe,
            &[
                DbValue::Text(sequence.clone()),
                DbValue::Text(sequence.to_uppercase()),
            ],
        )?;
        let exists = set
            .first()
            .and_then(|row| row.get(0))
            .and_then(DbValue::as_i64)
            .unwrap_or(0)
            > 0;
        if !exists {
            self.exec_ddl(session, mode, report, &create)?;
            report.created_sequences.push(sequence);
        }
        Ok(())
    }
}

/// 结构同步结果。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SchemaReport {
    /// 本次生效的迁移档位（对应 DH.NCode 的 `Db.Migration`）
    pub mode: Migration,
    /// 新建的表（只读档为“将新建”）
    pub created_tables: Vec<String>,
    /// 补充的列（表名, 列名）
    pub added_columns: Vec<(String, String)>,
    /// 补建的序列（Oracle 自增序列 SEQ_{表名}）
    pub created_sequences: Vec<String>,
    /// 补充的索引（表名, 索引名）
    pub added_indexes: Vec<(String, String)>,
    /// 修改的列（`Full` 档：表名, 列名）
    pub altered_columns: Vec<(String, String)>,
    /// 删除的多余列（`Full` 档：表名, 列名）
    pub dropped_columns: Vec<(String, String)>,
    /// 删除的多余索引（`Full` 档：表名, 索引名）
    pub dropped_indexes: Vec<(String, String)>,
    /// 只读档（`ReadOnly`）收集的“将执行”DDL，供人工执行
    pub pending_sql: Vec<String>,
    /// 无法自动处理项的说明（如某数据库不支持修改列类型）
    pub notes: Vec<String>,
}

impl SchemaReport {
    /// 是否没有任何变更（只读档含待执行 DDL 时同样视为有变更）。
    /// <returns>是否为空报告</returns>
    pub fn is_empty(&self) -> bool {
        self.created_tables.is_empty()
            && self.added_columns.is_empty()
            && self.created_sequences.is_empty()
            && self.added_indexes.is_empty()
            && self.altered_columns.is_empty()
            && self.dropped_columns.is_empty()
            && self.dropped_indexes.is_empty()
            && self.pending_sql.is_empty()
    }
}

impl fmt::Display for SchemaReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("数据库结构已是最新");
        }
        write!(
            f,
            "新建表 {} 张，补充列 {} 个，补充索引 {} 个",
            self.created_tables.len(),
            self.added_columns.len(),
            self.added_indexes.len()
        )?;
        if !self.altered_columns.is_empty() {
            write!(f, "，修改列 {} 个", self.altered_columns.len())?;
        }
        if !self.dropped_columns.is_empty() {
            write!(f, "，删除列 {} 个", self.dropped_columns.len())?;
        }
        if !self.dropped_indexes.is_empty() {
            write!(f, "，删除索引 {} 个", self.dropped_indexes.len())?;
        }
        if !self.pending_sql.is_empty() {
            write!(
                f,
                "（只读档：另有 {} 条待执行 DDL 见 pending_sql）",
                self.pending_sql.len()
            )?;
        }
        if !self.created_tables.is_empty() {
            write!(f, "；新建：{}", self.created_tables.join(", "))?;
        }
        if !self.added_columns.is_empty() {
            let list: Vec<String> = self
                .added_columns
                .iter()
                .map(|(t, c)| format!("{t}.{c}"))
                .collect();
            write!(f, "；补列：{}", list.join(", "))?;
        }
        if !self.added_indexes.is_empty() {
            let list: Vec<String> = self
                .added_indexes
                .iter()
                .map(|(t, i)| format!("{t}.{i}"))
                .collect();
            write!(f, "；补索引：{}", list.join(", "))?;
        }
        if !self.created_sequences.is_empty() {
            write!(f, "；补建序列：{}", self.created_sequences.join(", "))?;
        }
        if !self.altered_columns.is_empty() {
            let list: Vec<String> = self
                .altered_columns
                .iter()
                .map(|(t, c)| format!("{t}.{c}"))
                .collect();
            write!(f, "；改列：{}", list.join(", "))?;
        }
        if !self.dropped_columns.is_empty() {
            let list: Vec<String> = self
                .dropped_columns
                .iter()
                .map(|(t, c)| format!("{t}.{c}"))
                .collect();
            write!(f, "；删列：{}", list.join(", "))?;
        }
        if !self.dropped_indexes.is_empty() {
            let list: Vec<String> = self
                .dropped_indexes
                .iter()
                .map(|(t, i)| format!("{t}.{i}"))
                .collect();
            write!(f, "；删索引：{}", list.join(", "))?;
        }
        for note in &self.notes {
            write!(f, "；注意：{note}")?;
        }
        Ok(())
    }
}

/// 结构差异（对应 DH.NCode 的迁移预检；`alter_sql` 为 dry-run 导出的可执行脚本）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SchemaDiff {
    /// 模型有、数据库缺的表
    pub missing_tables: Vec<String>,
    /// 数据库有、模型没声明的表
    pub extra_tables: Vec<String>,
    /// 缺失的列（表名, 列名）
    pub missing_columns: Vec<(String, String)>,
    /// 多余的列（表名, 列名）
    pub extra_columns: Vec<(String, String)>,
    /// 缺失的索引（表名, 索引名）
    pub missing_indexes: Vec<(String, String)>,
    /// 多余的索引（表名, 索引名）
    pub extra_indexes: Vec<(String, String)>,
    /// 类型差异（只报告，不生成 DDL）
    pub type_mismatches: Vec<ColumnTypeMismatch>,
    /// 字符串列长度差异（扩大可由 `On` 档直接执行，缩窄仅 `Full` 档）
    pub length_mismatches: Vec<ColumnLengthMismatch>,
    /// 精度/小数位差异（如 `datetime` 与 `datetime(3)`；扩大可由 `On` 档直接执行，缩窄仅 `Full` 档）
    pub precision_mismatches: Vec<ColumnPrecisionMismatch>,
    /// **列变更统一列表**（[`Dal::apply_column_changes`] 的唯一输入；上方三个 `*_mismatches`
    /// 保留为报告/兼容视图，三种差异同时只会在本列表出现一次）
    pub column_changes: Vec<ColumnChangeInfo>,
    /// 可直接执行的补齐类脚本（建表 / 加列 / 建索引；任何非 `Off` 档均可用）
    pub alter_sql: Vec<String>,
    /// 修改/删除类脚本（**仅 `Full` 档可执行**：改列类型、删多余列/索引；dry-run 预览用，执行前请确认数据影响）
    pub full_sql: Vec<String>,
}

impl SchemaDiff {
    /// 是否完全一致（无差异）。
    pub fn is_empty(&self) -> bool {
        self.missing_tables.is_empty()
            && self.extra_tables.is_empty()
            && self.missing_columns.is_empty()
            && self.extra_columns.is_empty()
            && self.missing_indexes.is_empty()
            && self.extra_indexes.is_empty()
            && self.type_mismatches.is_empty()
            && self.length_mismatches.is_empty()
            && self.precision_mismatches.is_empty()
            && self.column_changes.is_empty()
    }
}

/// 列结构差异的种类（判定一次、执行一次；新增种类时只需在
/// [`Dal::classify_column_change`] 加分支，不必再加执行函数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnChangeKind {
    /// 基础类型不同（如 `int` → `nvarchar(50)`）：仅 `Full` 档
    Type,
    /// 字符串长度差异（放宽可在 `On` 档，缩窄仅 `Full` 档）
    Length,
    /// 精度/小数位差异（`datetime` → `datetime(3)`、`decimal(18,2)` → `decimal(18,4)`）
    Precision,
}

/// 单列结构变更（统一形态：检测一处产出、执行一处消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnChangeInfo {
    /// 表名（物理名）
    pub table: String,
    /// 列名（物理名）
    pub column: String,
    /// 变更种类
    pub kind: ColumnChangeKind,
    /// 模型期望值（类型文本或长度文本）
    pub expected: String,
    /// 库端现值（类型文本或长度文本）
    pub actual: String,
    /// 是否为放宽（`true` 时 `On` 档即执行；类型变更恒 `false`）
    pub widening: bool,
}

impl ColumnChangeInfo {
    /// 报告/日志用的一句话描述：`表.列 种类 库现值 → 模型期望`。
    pub fn label(&self) -> String {
        let kind = match self.kind {
            ColumnChangeKind::Type => "类型",
            ColumnChangeKind::Length => "长度",
            ColumnChangeKind::Precision => "精度",
        };
        format!(
            "{}.{}：{kind} {} → {}",
            self.table, self.column, self.actual, self.expected
        )
    }
}

/// 列精度/小数位差异（模型预期 vs 数据库实际；基础类型相同，仅括号参数不同）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnPrecisionMismatch {
    /// 表名
    pub table: String,
    /// 列名
    pub column: String,
    /// 模型预期类型文本（按方言生成，如 `datetime(3)`）
    pub expected: String,
    /// 数据库实际原始类型（如 `datetime`）
    pub actual: String,
    /// 是否为放宽（`true` 时 `On` 档即会执行，`false` 需 `Full`）
    pub widening: bool,
}

/// 字符串列长度差异（模型预期 vs 数据库实际；`0` 表示不限长度/大文本）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnLengthMismatch {
    /// 表名
    pub table: String,
    /// 列名
    pub column: String,
    /// 模型预期长度（`0` 均为不限）
    pub expected: i32,
    /// 数据库实际长度（`0` 均为不限）
    pub actual: i32,
    /// 是否为放宽（模型长度 > 库长度；`true` 时 `On` 档即会执行，`false` 需 `Full`）
    pub widening: bool,
}

/// 列类型差异（模型预期 vs 数据库实际）。
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnTypeMismatch {
    /// 表名
    pub table: String,
    /// 列名
    pub column: String,
    /// 模型预期类型（按方言生成）
    pub expected: String,
    /// 数据库实际原始类型
    pub actual: String,
}

/// 是否为主键/自动索引名（不允许删除：SQLite 的 `sqlite_autoindex_*`、PostgreSQL 的 `*_pkey`、
/// MySQL/SQLServer 的 `PRIMARY` 等——这些由主键约束隐式维护）。
fn is_primary_index_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("sqlite_autoindex")
        || lower.ends_with("_pkey")
        || lower == "primary"
        || lower.starts_with("primary_key")
}

/// 索引列集合是否一致（同列且同序，忽略大小写）。
fn same_index(a: &[String], b: &[String]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// DDL 的「目标状态已达成」类错误（并发启动 / 重复执行时出现，可以安全跳过）。
///
/// - 1060 `Duplicate column name`：补列时另一个进程已经加了；
/// - 1061 `Duplicate key name`：补索引时另一个进程已经加了；
/// - 1091 `Can't DROP ...; check that column/key exists`：删索引/列时另一个进程已经删了；
/// - 1050 `Table already exists`：建表时另一个进程已经建了。
///
/// 这些不是权限问题，也不代表结构不对——目标状态已经达成。若当作失败，`sync_schema` 会在
/// 第一条处中断，后面的表/列/索引本轮都不再同步。
fn is_idempotent_ddl_error(err: &Error) -> bool {
    let Error::Db(msg) = err else {
        return false;
    };
    // 各驱动的错误文本形态不同（见 `catalog`/各 `*_to_dbvalue` 的 `map_err`），这里按方言前缀匹配：
    // - MySQL：`ERROR 1060/1061/1091/1050`；
    // - SQLite（rusqlite 原文）：`duplicate column name` / `index … already exists` / `table … already exists`；
    // - PostgreSQL：`SQLSTATE 42701`（duplicate_column）/ `42P07`（duplicate_table|relation）/ `42710`（duplicate_object）；
    // - Oracle：`ORA-01430`（column already exists）/ `ORA-00955`（name is already used）；
    // - SQL Server：`There is already an object named` / `Column names in each table must be unique`；
    // - DuckDB：`already exists`（其 `Catalog Error` 文本）。
    const MARKERS: [&str; 14] = [
        // MySQL
        "error 1060",
        "error 1061",
        "error 1091",
        "error 1050",
        "duplicate key name",
        "duplicate column name",
        // SQLite / DuckDB（rusqlite / duckdb 原文里都是 `... already exists`）
        "already exists",
        // PostgreSQL
        "sqlstate 42701",
        "sqlstate 42p07",
        "sqlstate 42710",
        // Oracle
        "ora-01430",
        "ora-00955",
        // SQL Server
        "there is already an object named",
        "column names in each table must be unique",
    ];
    let lower = msg.to_ascii_lowercase();
    MARKERS.iter().any(|m| lower.contains(m))
}

/// MySQL 建函数索引 / JSON 多值索引时的「隐藏生成列顺序」误报（`ERROR 3107`）。
///
/// 只在「本会话先读过 `information_schema`」时出现（2026-11-08 在 8.0.28 实测）；
/// 换一条新物理连接即可成功，因此由 [`Dal::exec_ddl`] 重试。
fn is_generated_column_order_error(err: &Error) -> bool {
    matches!(err, Error::Db(msg) if msg.contains("ERROR 3107"))
}

/// SurrealDB 序列定义里是不是 `BATCH 1`（形如 `DEFINE SEQUENCE seq_x BATCH 1 START 1`）。
///
/// 只看 `BATCH` 后紧跟的那个数；没有 `BATCH` 关键字时按 SurrealDB 默认（=1）处理 → `true`。
fn surreal_sequence_batch_is_one(definition: &str) -> bool {
    let mut tokens = definition.split_whitespace();
    while let Some(token) = tokens.next() {
        if token.eq_ignore_ascii_case("BATCH") {
            return tokens.next().map(|v| v == "1").unwrap_or(false);
        }
    }
    true
}

/// MySQL 1089：整键前缀长度非法（典型：给 `varchar(50)` 列加了 `(191)` 前缀）。
///
/// 成因：模型里 `String` 列**没声明 Length** 时被当成 `longtext` → 索引 DDL 带 `(191)` 前缀；
/// 而线上表是 C# 建的短 `varchar`（`String` 无 `[DataLength]` 时 XCode 默认短字符串），
/// 前缀长度超过列定义长度 → `ERROR 1089 Incorrect prefix key`。
///
/// `pub(crate)`：`meta.rs` 的在线库管理 DDL 也要复用它（别各写一套）。
pub(crate) fn is_prefix_key_too_long(err: &Error) -> bool {
    matches!(err, Error::Db(msg) if msg.contains("ERROR 1089"))
}

/// MySQL 1071：索引键超过**行格式**允许的长度（`COMPACT`/`REDUNDANT` 只有 767 字节）。
///
/// 典型现场：表是老库按 `COMPACT` 建的，而模型里 `varchar(200)` 在 utf8mb4 下占 800 字节，
/// 再叠一列（如 `int` 4 字节）必然超限。三种改法里**只有放开行格式是无损的**
/// （索引加前缀会改变唯一性语义、缩短列会截断数据）→ 由 [`relax_row_format_on`] 自动执行。
///
/// 与 1089 的区别：1089 是「前缀比列还长」（SQL 写错了），1071 是「列本身加起来就超过行格式上限」
/// （表结构/服务端配置问题），所以不能靠改 SQL 解决。
pub(crate) fn is_key_length_exceeded(err: &Error) -> bool {
    matches!(err, Error::Db(msg)
        if msg.contains("ERROR 1071") || msg.contains("Specified key was too long"))
}

/// 把表行格式改成 `DYNAMIC`（仅 MySQL），突破 `COMPACT`/`REDUNDANT` 的 767 字节索引键上限。
///
/// `ALTER TABLE ... ROW_FORMAT=DYNAMIC` **不改数据、不改列语义**，只让索引键上限从 767 字节
/// 提升到 3072 字节（还需服务端 `innodb_large_prefix=ON`，MySQL 5.7+/8 默认开启）。
///
/// 失败（MyISAM / 5.6 Antelope / 无 ALTER 权限）**不抛错**：返回 `false` 让调用方按原错误交人工，
/// 具体原因用 `eprintln!` 落到启动日志（不吞异常）。
///
/// # 参数
/// - `kind`：数据库方言（非 MySQL 直接返回 `false`）
/// - `session`：执行 DDL 的会话
/// - `table_name`：物理表名
///
/// # 返回值
/// 是否真的改成功（调用方据此决定要不要重试原 DDL）
pub(crate) fn relax_row_format_on(
    kind: DatabaseKind,
    session: &mut dyn SqlSession,
    table_name: &str,
) -> bool {
    if kind != DatabaseKind::MySql {
        return false;
    }
    let sql = format!("ALTER TABLE {} ROW_FORMAT=DYNAMIC", kind.quote(table_name));
    match session.execute_ddl(&sql) {
        Ok(_) => {
            eprintln!(
                "[schema] 表 {table_name} 行格式已改为 DYNAMIC（原 COMPACT/REDUNDANT 的 \
                 767 字节索引键上限不够用），即将重试原 DDL"
            );
            true
        }
        Err(e) => {
            eprintln!("[schema] 表 {table_name} 行格式调整失败，按原错误交人工：{e}\n  SQL: {sql}");
            false
        }
    }
}

/// 去掉 MySQL 索引 DDL 里的 `(191)` 前缀（1089 降级重试用）。
///
/// 例：`... ON \`T\` (\`Mac\`(191))` → `... ON \`T\` (\`Mac\`)`；
/// 多列索引里的每个 `(191)` 都会被去掉。没有任何 `(191)` 时原样返回（调用方据此判断不必重试）。
pub(crate) fn strip_mysql_index_prefix(sql: &str) -> String {
    let pat = format!("({})", crate::dialect::MYSQL_INDEX_PREFIX_CHARS);
    sql.replace(&pat, "")
}

/// 宽松比较列类型：只比较基础类型名（忽略长度/精度/大小写），并处理常见等价别名。
fn same_base_type(expected: &str, actual: &str) -> bool {
    /// 取类型主名：去掉括号参数与后续修饰（如 `timestamp without time zone` → `timestamp`）。
    fn base(text: &str) -> String {
        let lower = text.trim().to_ascii_lowercase();
        lower
            .split(['(', ' '])
            .next()
            .unwrap_or("")
            .trim_end_matches(')')
            .to_string()
    }
    let (e, a) = (base(expected), base(actual));
    if e == a {
        return true;
    }
    matches!(
        (e.as_str(), a.as_str()),
        ("integer", "int")
            | ("int", "integer")
            | ("serial", "integer")
            | ("serial", "int4")
            | ("serial8", "bigint")
            | ("serial8", "int8")
            | ("boolean", "bool")
            | ("bool", "boolean")
            | ("single", "float4")
            | ("float4", "single")
            | ("double", "float8")
            | ("float8", "double")
            | ("double", "float")
            | ("varchar", "character")
            | ("character", "varchar")
            | ("nvarchar", "varchar")
            | ("varchar", "nvarchar")
            | ("nvarchar", "character")
            | ("character", "nvarchar")
            | ("datetime", "timestamp")
            | ("timestamp", "datetime")
            | ("decimal", "numeric")
            | ("numeric", "decimal")
            | ("blob", "bytea")
            | ("bytea", "blob")
    )
}

/// 取类型文本的括号参数：`datetime(3)` → `[3]`，`decimal(18,2)` → `[18,2]`；无括号返回空。
fn type_params(text: &str) -> Vec<i32> {
    let Some(start) = text.find('(') else {
        return Vec::new();
    };
    let rest = &text[start + 1..];
    let Some(end) = rest.find(')') else {
        return Vec::new();
    };
    rest[..end]
        .split(',')
        .filter_map(|p| p.trim().parse::<i32>().ok())
        .collect()
}

/// 精度/小数位差异判定（纯函数，便于单测）。
///
/// # 参数
/// - `data_type`：模型列类型
/// - `expected`：模型按方言生成的类型文本（如 `datetime(3)`）
/// - `actual_raw`：库端原始类型文本（如 `datetime`）
/// - `db_precision` / `db_scale`：库端目录精度/小数位（裸 `decimal` 由目录给出 10/0）
///
/// # 返回值
/// `(模型类型文本, 库类型文本, 是否放宽)`；无差异/不归本函数处理时 `None`。
fn precision_change_of(
    data_type: crate::types::DataType,
    expected: &str,
    actual_raw: &str,
    db_precision: i32,
    db_scale: i32,
) -> Option<(String, String, bool)> {
    match data_type {
        // 小数秒位数：`datetime` / `datetime(0)` 视为 0；`datetime(3)` → 3
        crate::types::DataType::DateTime => {
            let e = type_params(expected).first().copied().unwrap_or(0).max(0);
            let a = type_params(actual_raw).first().copied().unwrap_or(0).max(0);
            if e == a {
                None
            } else {
                Some((expected.to_string(), actual_raw.to_string(), e > a))
            }
        }
        // 精度/小数位：库端取目录值（比解析类型文本更可靠，裸 `decimal` 也能拿到 10/0）
        crate::types::DataType::Decimal => {
            let params = type_params(expected);
            let ep = params.first().copied().unwrap_or(0).max(0);
            let es = params.get(1).copied().unwrap_or(0).max(0);
            let (ap, a_scale) = (db_precision.max(0), db_scale.max(0));
            if ep == ap && es == a_scale {
                None
            } else {
                let widening =
                    ep >= ap && es >= a_scale && (ep > ap || es > a_scale);
                Some((expected.to_string(), actual_raw.to_string(), widening))
            }
        }
        _ => None,
    }
}

/// 表操作句柄（绑定模型中的某张表）。
pub struct TableRef<'a> {
    /// 所属数据访问层
    dal: &'a Dal,
    /// 表定义
    table: &'a TableMeta,
    /// 物理表名覆盖（分表场景：模型表 → 分表物理表；None 时用模型的物理名）
    table_name: Option<String>,
    /// 时间分表规格（`Some` = 表级 `DataScale="timeShard:..."`，CRUD 自动路由；
    /// 显式物理表（[`Dal::table_as`]）时为 `None`，防递归）
    shard: Option<Arc<crate::model::ShardSpec>>,
}

impl<'a> TableRef<'a> {
    /// 表定义。
    pub fn meta(&self) -> &'a TableMeta {
        self.table
    }

    /// 实际操作的物理表名（分表覆盖优先，否则取模型物理名）。
    pub fn physical_name(&self) -> &str {
        self.table_name
            .as_deref()
            .unwrap_or_else(|| self.table.effective_table_name())
    }

    /// 时间分表规格（`None` = 不分表；[`Dal::table_as`] 显式物理表恒为 `None`）。
    pub(crate) fn shard_spec(&self) -> Option<&crate::model::ShardSpec> {
        self.shard.as_deref()
    }

    /// 所属数据访问层。
    pub(crate) fn dal(&self) -> &'a Dal {
        self.dal
    }

    /// 是否为视图表（对应 DH.NCode `TableItem.IsView`）。
    pub fn is_view(&self) -> bool {
        self.table.is_view
    }

    /// 视图表拒绝写入（对齐 C# `if (DataTable.IsView) throw new NotSupportedException("视图无法添删改！")`）。
    fn ensure_writable(&self) -> Result<()> {
        if self.table.is_view {
            return Err(Error::Unsupported(format!(
                "视图无法添删改！（{}）",
                self.table.name
            )));
        }
        Ok(())
    }

    /// 插入一行，返回自增主键（无自增列时返回 0）。
    ///
    /// 自增回写策略按数据库区分：
    /// - PostgreSQL 系：`INSERT ... RETURNING 列`（与 DH.NCode 的 `RETURNING *` 一致），直接回读
    /// - Oracle：插入语句携带 `SEQ_{表名}.NEXTVAL`（由 [`sqlbuild::insert_sql`] 注入），随后读取序列 CURRVAL
    /// - 其余：插入后通过会话读取自增函数（`last_insert_rowid()` / `LAST_INSERT_ID()` / `SCOPE_IDENTITY()`）
    pub fn insert(&self, session: &mut dyn SqlSession, fields: &[(&str, DbValue)]) -> Result<i64> {
        self.ensure_writable()?;
        // 无拦截器且非分表：借用列集直接构建，省每列一次 String 分配
        if !crate::interceptor::has_registered() && self.shard_spec().is_none() {
            return self.insert_borrowed_single(session, fields);
        }
        // 拦截器补全审计字段（对应实体拦截器 OnValid）
        let values =
            crate::interceptor::prepare(self.table, crate::interceptor::DataMethod::Insert, fields);
        self.insert_prepared_owned(session, values)
    }

    /// 插入一行（列集合已拥有：值直接移入 SQL 参数，省一次克隆）。
    pub fn insert_owned(
        &self,
        session: &mut dyn SqlSession,
        fields: Vec<(String, DbValue)>,
    ) -> Result<i64> {
        self.ensure_writable()?;
        let values = crate::interceptor::prepare_owned(
            self.table,
            crate::interceptor::DataMethod::Insert,
            fields,
        );
        self.insert_prepared_owned(session, values)
    }

    /// 插入一行（**已执行拦截器补全**的字段）。
    ///
    /// 供批量写入的回退路径复用，避免拦截器重复执行；单行 [`TableRef::insert`] 亦委托至此。
    pub(crate) fn insert_prepared(
        &self,
        session: &mut dyn SqlSession,
        fields: &[(&str, DbValue)],
    ) -> Result<i64> {
        // 已执行拦截器；非分表时直接借用构建（批量回退路径复用）
        if self.shard_spec().is_none() {
            return self.insert_borrowed_single(session, fields);
        }
        let owned: Vec<(String, DbValue)> = fields
            .iter()
            .map(|(name, value)| (name.to_string(), value.clone()))
            .collect();
        self.insert_prepared_owned(session, owned)
    }

    /// 插入一行（**已执行拦截器补全**且列集合已拥有：值移入 SQL 参数）。
    pub(crate) fn insert_prepared_owned(
        &self,
        session: &mut dyn SqlSession,
        fields: Vec<(String, DbValue)>,
    ) -> Result<i64> {
        // 透明分表：表带 `DataScale="timeShard:..."` 时按分表字段值路由
        if let Some(spec) = self.shard_spec().cloned() {
            return self.insert_auto_sharded(session, &spec, fields);
        }
        self.insert_prepared_owned_single(session, fields)
    }

    /// 插入一行（**单表**实现：不做分表路由，分表引擎内部直接调用）。
    pub(crate) fn insert_prepared_owned_single(
        &self,
        session: &mut dyn SqlSession,
        fields: Vec<(String, DbValue)>,
    ) -> Result<i64> {
        let (sql, params) = sqlbuild::insert_sql_owned_named(
            self.dal.kind,
            self.table,
            self.physical_name(),
            fields,
        )?;
        self.execute_insert_sql(session, sql, params)
    }

    /// 无拦截器/非分表快路：借用列集直接构建 INSERT（跳过 owned 转换）。
    fn insert_borrowed_single(
        &self,
        session: &mut dyn SqlSession,
        fields: &[(&str, DbValue)],
    ) -> Result<i64> {
        let (sql, params) =
            sqlbuild::insert_sql_named(self.dal.kind, self.table, self.physical_name(), fields)?;
        self.execute_insert_sql(session, sql, params)
    }

    /// 执行已构建的 INSERT：自增回写（PG/DuckDB `RETURNING`、其余会话函数）与缓存失效。
    fn execute_insert_sql(
        &self,
        session: &mut dyn SqlSession,
        mut sql: String,
        params: Vec<DbValue>,
    ) -> Result<i64> {
        let identity = self.table.identity();

        if let Some(id_col) = identity
            && (self.dal.kind.is_postgres_family() || self.dal.kind == DatabaseKind::DuckDb)
        {
            sql.push_str(" RETURNING ");
            sql.push_str(
                &self
                    .dal
                    .kind
                    .quote(self.table.effective_column_name(id_col)),
            );
            self.dal.log_sql(&sql);
            let set = session.query_owned(&sql, params)?;
            // 写入使缓存失效（对应 DH.NCode：任何添删改都让缓存马上过期）
            self.dal.invalidate_cache(self.physical_name());
            return Ok(set
                .first()
                .and_then(|row| row.get(0))
                .and_then(DbValue::as_i64)
                .unwrap_or(0));
        }

        self.dal.log_sql(&sql);
        let id = if identity.is_some() {
            session.insert_and_get_identity_owned(&sql, params, Some(self.physical_name()))?
        } else {
            session.execute_owned(&sql, params)?;
            0
        };
        // 写入使缓存失效（对应 DH.NCode：任何添删改都让缓存马上过期）
        self.dal.invalidate_cache(self.physical_name());
        Ok(id)
    }

    /// 批量插入（对应 C# `EntityExtension.Insert(list)` → `IDbSession.Insert(table, columns, list)`）。
    ///
    /// - `rows`：每行一组 `(字段, 值)`；列集以首行为准，其余行按列名（大小写不敏感）投影，缺失补 `NULL`；
    /// - 每行先执行拦截器补全（与单行 [`TableRef::insert`] 一致）；
    /// - **首行自增列为 0 或缺失 → 整批排除自增列**（由数据库生成；对齐 C# `BuildInsertColumns`，
    ///   需要显式指定自增值时请按"含/不含自增值"拆批调用）；
    /// - 支持多行 `VALUES` 的数据库整批写入（`batch_size` 默认按方言：MySQL `500`、其余 `5000`，
    ///   再按数据库单语句参数上限收紧）；
    ///   其余数据库回退逐行执行（语义一致，仅少一次往返的优化不生效）；
    /// - **不保证回写自增主键**（与 C# `BatchInsert` 一致）；无自增的雪花主键请先填值
    ///   （分表批量 [`crate::entity::Entity::insert_batch_sharded`] 会自动生成）；
    /// - 返回受影响行数；任一分块失败即中止（已执行的分块不回滚，需要原子性请自行包裹事务）。
    pub fn insert_batch(
        &self,
        session: &mut dyn SqlSession,
        rows: &[Vec<(&str, DbValue)>],
        batch_size: Option<usize>,
    ) -> Result<u64> {
        self.write_batch(session, rows, BatchWriteMode::Insert, batch_size)
    }

    /// 通用批量写入（对应 C# `IDbSession.Insert / InsertIgnore / Replace / Upsert` 的多行实现）。
    ///
    /// - `rows`：每行一组 `(字段, 值)`；列集以首行为准，其余行按列名（大小写不敏感）投影，缺失补 `NULL`；
    /// - 每行先执行拦截器补全（与单行 [`TableRef::insert`] 一致）；
    /// - **首行自增列为 0 或缺失 → 整批排除自增列**（由数据库生成；对齐 C# `BuildInsertColumns`，
    ///   需要显式指定自增值时请按"含/不含自增值"拆批调用）；
    /// - 模式支持：`Insert`（不支持多行的方言回退逐行）、`InsertIgnore`/`Replace`（方言不支持时报错，
    ///   无安全回退）、`Upsert`（SQLite/MySQL/PostgreSQL/DuckDB 多行 `On Conflict`；其余方言回退逐行
    ///   ——查主键后更新/插入）；
    /// - **`Upsert`/`Replace` 是整行语义**（冲突时覆盖全部非主键列；`Replace` 为先删后插），
    ///   多个应用共享同一张表时禁用，改用 [`TableRef::update_by_pk`] / [`TableRef::update_where`]
    ///   只写变化的列（详见 `docs/使用规范.md` §4.5）；
    /// - `batch_size` 默认 [`crate::batch::DEFAULT_INSERT_BATCH_SIZE`] = 5000，再按数据库单语句参数上限收紧；
    /// - **不保证回写自增主键**（与 C# `BatchInsert` 一致）；无自增的雪花主键请先填值
    ///   （分表批量 [`crate::entity::Entity::insert_batch_sharded`] / [`crate::entity::Entity::upsert_batch_sharded`] 会自动生成）；
    /// - 返回受影响行数；任一分块失败即中止（已执行的分块不回滚，需要原子性请自行包裹事务）。
    pub fn write_batch(
        &self,
        session: &mut dyn SqlSession,
        rows: &[Vec<(&str, DbValue)>],
        mode: BatchWriteMode,
        batch_size: Option<usize>,
    ) -> Result<u64> {
        self.ensure_writable()?;
        // 无拦截器：直接用借用行执行（分表也走借用行，省每行每列一次 String 分配 + 值 clone）
        if !crate::interceptor::has_registered() {
            if let Some(spec) = self.shard_spec().cloned() {
                return self.write_batch_auto_sharded(session, &spec, rows, mode, batch_size);
            }
            return self.write_batch_borrowed_single(session, rows, mode, batch_size);
        }
        let prepared: Vec<Vec<(String, DbValue)>> = rows
            .iter()
            .map(|fields| {
                crate::interceptor::prepare(
                    self.table,
                    crate::interceptor::DataMethod::Insert,
                    fields,
                )
            })
            .collect();
        self.write_batch_prepared(session, &prepared, mode, batch_size)
    }

    /// 通用批量写入（**已执行拦截器补全**的行；分表批量路径复用，避免拦截器重复执行）。
    pub(crate) fn write_batch_prepared(
        &self,
        session: &mut dyn SqlSession,
        rows: &[Vec<(String, DbValue)>],
        mode: BatchWriteMode,
        batch_size: Option<usize>,
    ) -> Result<u64> {
        // 透明分表：按分表字段逐行分组后分组写入（对齐 C# `BatchInsert` 的分表分支）
        if let Some(spec) = self.shard_spec().cloned() {
            return self.write_batch_auto_sharded(session, &spec, rows, mode, batch_size);
        }
        self.write_batch_prepared_single(session, rows, mode, batch_size)
    }

    /// 通用批量写入（**单表**实现：不分组）。
    pub(crate) fn write_batch_prepared_single(
        &self,
        session: &mut dyn SqlSession,
        rows: &[Vec<(String, DbValue)>],
        mode: BatchWriteMode,
        batch_size: Option<usize>,
    ) -> Result<u64> {
        let refs: Vec<&Vec<(String, DbValue)>> =
            rows.iter().filter(|row| !row.is_empty()).collect();
        self.write_batch_rows_core(session, &refs, mode, batch_size)
    }

    /// 借用行版本的批量写入（无拦截器/非分表快路）。
    fn write_batch_borrowed_single(
        &self,
        session: &mut dyn SqlSession,
        rows: &[Vec<(&str, DbValue)>],
        mode: BatchWriteMode,
        batch_size: Option<usize>,
    ) -> Result<u64> {
        let refs: Vec<&Vec<(&str, DbValue)>> = rows.iter().filter(|row| !row.is_empty()).collect();
        self.write_batch_rows_core(session, &refs, mode, batch_size)
    }

    /// 批量写入核心（泛型行：owned 与借用共用；分表路由在调用方处理）。
    pub(crate) fn write_batch_rows_core<F: BatchField>(
        &self,
        session: &mut dyn SqlSession,
        rows: &[&Vec<F>],
        mode: BatchWriteMode,
        batch_size: Option<usize>,
    ) -> Result<u64> {
        self.ensure_writable()?;
        // 服务端探测（一次 `SELECT VERSION()`，此后读缓存）：批大小（wodenbase 用 2000）与能力位靠它。
        self.dal.ensure_server(session);
        let Some(first) = rows.first() else {
            return Ok(0);
        };
        let batch = batch_size
            .unwrap_or_else(|| self.dal.default_insert_batch_size())
            .max(1);

        // 列集 = 首行列集；首行自增列为 0/缺失 → 整批排除自增列（对齐 C# `BuildInsertColumns`）
        let identity = self.table.identity().map(|c| c.name.clone());
        let drop_identity = identity.as_ref().is_some_and(|name| {
            first
                .find_value(name)
                .and_then(DbValue::as_i64)
                .unwrap_or(0)
                == 0
        });
        let columns: Vec<&str> = (0..first.len())
            .filter_map(|index| first.get(index))
            .map(|(name, _)| name)
            .filter(|name| {
                !(drop_identity
                    && identity
                        .as_deref()
                        .is_some_and(|id| name.eq_ignore_ascii_case(id)))
            })
            .collect();
        if columns.is_empty() {
            return Err(Error::Model(format!(
                "表 {} 的批量写入没有可写字段",
                self.table.name
            )));
        }

        let mut affected = 0u64;
        match mode {
            BatchWriteMode::Insert => {
                if self.dal.kind.supports_multi_row_insert() {
                    affected += self.exec_multi_write(session, rows, &columns, batch, mode)?;
                } else {
                    // 回退逐行（拦截器已补全，不再重复执行）
                    for row in rows {
                        let fields: Vec<(&str, DbValue)> = (0..row.len())
                            .filter_map(|index| row.get(index))
                            .map(|(name, value)| (name, value.clone()))
                            .collect();
                        let _ = self.insert_prepared(session, &fields)?;
                        affected += 1;
                    }
                }
            }
            BatchWriteMode::InsertIgnore | BatchWriteMode::Replace => {
                // 方言不支持时由 SQL 组装报错（无安全回退）
                affected += self.exec_multi_write(session, rows, &columns, batch, mode)?;
            }
            BatchWriteMode::Upsert => {
                if self.dal.kind.supports_multi_upsert() {
                    affected += self.exec_multi_write(session, rows, &columns, batch, mode)?;
                } else {
                    // 回退：逐行查主键后更新/插入（与队列 Upsert 同语义）
                    affected += self.upsert_rows_fallback(session, rows)?;
                }
            }
        }
        // MySQL 的 `ON DUPLICATE KEY UPDATE` 对「插入」行返回 1、对「更新」行返回 **2**，
        // 把驱动返回值直接当行数用会让重复上报的统计翻倍（实测 20 万行 Upsert 记成 40 万）。
        // 只要本批有任意行发生变化，其逻辑行数就是行数本身；全部无变化时才是 0。
        if mode == BatchWriteMode::Upsert && self.dal.kind == DatabaseKind::MySql && affected > 0 {
            affected = rows.len() as u64;
        }
        self.dal.invalidate_cache(self.physical_name());
        Ok(affected)
    }

    /// 原生批量插入（可选快路）：先按列对齐取值，再问驱动「这批能不能走原生」。
    ///
    /// 返回 `Ok(Some(行数))` = 已全部写入；`Ok(None)` = 驱动不走原生，调用方沿用 SQL 文本路径。
    /// 按整批一次性判定（不做「一部分原生一部分文本」的混合写），避免语义分叉。
    fn try_native_insert<F: BatchField>(
        &self,
        session: &mut dyn SqlSession,
        rows: &[&Vec<F>],
        columns: &[&str],
        per_statement: usize,
    ) -> Result<Option<u64>> {
        let mut payload: Vec<Vec<DbValue>> = Vec::with_capacity(rows.len());
        for row in rows {
            let mut values = Vec::with_capacity(columns.len());
            for column in columns {
                values.push(row.find_value(column).cloned().unwrap_or(DbValue::Null));
            }
            payload.push(values);
        }
        if !session.can_insert_rows_native(columns, &payload) {
            return Ok(None);
        }
        let table = self.physical_name().to_string();
        let mut affected = 0u64;
        for chunk in payload.chunks(per_statement.max(1)) {
            affected += session.insert_rows_native(&table, columns, chunk)?;
        }
        Ok(Some(affected))
    }

    /// 多连接并行原生批量插入（**仅 SurrealDB WS**）。
    ///
    /// 实测（2026-12-31，release 4.1.0-nightly，2 万行 4 列，WS `/rpc` 内存引擎）：**写并发能不能扩展
    /// 取决于表是不是 SCHEMAFULL**——
    /// - **SCHEMAFULL**（ORM `sync_schema` 建的就是这种，带字段定义 + 唯一索引 + 自增序列）：
    ///   1 连接 16,956 → 2 连接 15,523 → 4 连接 12,551 → 8 连接 9,871 行/秒（**连越多越慢**）；
    ///   ORM 端到端实测同向：串行 16,869 / 4 worker 17,675 / **8 worker 11,179**；
    /// - **SCHEMALESS**：1 连接 71,358 → 2 连接 139,122 → 4 连接 253,088 → 8 连接 363,816（一路扩展）。
    ///
    /// 所以 worker 上限压回 **4**（SCHEMAFULL 下与串行持平/略好，8 则明显倒退）；不设 1 是为了
    /// 手建的 SCHEMALESS 表还能吃到并行的 5 倍提速。
    /// （wodenbase 相反：写并发越高越掉，1 连接 288k → 2 连接 257k → 4 连接 177k，所以这里只对 SurrealDB 开。）
    ///
    /// 启用条件（任一不满足即返回 `Ok(None)` 走串行）：
    /// - 方言是 SurrealDB 且连接池开着；
    /// - **外层不在事务里**（`session.in_transaction()`）—— 多连接没法保持单事务语义；
    /// - 至少有多于一个分块可切；
    /// - 驱动声明该批值能无损走原生（`can_insert_rows_native`）；
    /// - 连接池还有空位（`pool_stats().max - live`），worker 数按其收紧，最多 [`PARALLEL_INSERT_WORKERS`]。
    fn try_parallel_native_insert<F: BatchField>(
        &self,
        session: &mut dyn SqlSession,
        rows: &[&Vec<F>],
        columns: &[&str],
        per_statement: usize,
    ) -> Result<Option<u64>> {
        /// 并行 worker 上限：4。SCHEMAFULL 表上写并发**不扩展**（1→8 连接：16,956→9,871 行/秒），
        /// 8 个 worker 实测比串行掉 34%；4 个与串行持平（ORM 端到端 17,675 vs 16,869）。
        /// 手建 SCHEMALESS 表才吃扩展（8 连接 363,816 行/秒）→ 保留并行但不往上调。
        const PARALLEL_INSERT_WORKERS: usize = 4;

        if self.dal.kind != DatabaseKind::SurrealDb
            || session.in_transaction()
            || !self.dal.pooling_enabled()
        {
            return Ok(None);
        }
        let per_statement = per_statement.max(1);
        if rows.len() <= per_statement {
            return Ok(None); // 单块，没什么可并行的
        }
        let mut payload: Vec<Vec<DbValue>> = Vec::with_capacity(rows.len());
        for row in rows {
            let mut values = Vec::with_capacity(columns.len());
            for column in columns {
                values.push(row.find_value(column).cloned().unwrap_or(DbValue::Null));
            }
            payload.push(values);
        }
        if !session.can_insert_rows_native(columns, &payload) {
            return Ok(None);
        }
        // 按池剩余容量收紧 worker 数（池满时 checkout 会等 10s → 必须自己先挡住）
        let stats = self.dal.pool_stats();
        let room = if stats.max == 0 {
            PARALLEL_INSERT_WORKERS
        } else {
            stats.max.saturating_sub(stats.live)
        };
        let workers = PARALLEL_INSERT_WORKERS.min(room);
        if workers < 2 {
            return Ok(None);
        }

        let table = self.physical_name().to_string();
        let columns_owned: Vec<String> = columns.iter().map(|c| (*c).to_string()).collect();
        let part_len = payload.len().div_ceil(workers);
        let dal = &self.dal;
        let mut total = 0u64;
        let mut first_error: Option<Error> = None;
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for part in payload.chunks(part_len) {
                let table = table.as_str();
                let columns_owned = &columns_owned;
                handles.push(scope.spawn(move || -> Result<u64> {
                    // 从连接池额外借一条连接（池容量已在上面按 stats 收紧）
                    let mut extra = dal.open_session()?;
                    let cols: Vec<&str> = columns_owned.iter().map(String::as_str).collect();
                    let mut written = 0u64;
                    for chunk in part.chunks(per_statement) {
                        written += extra.insert_rows_native(table, &cols, chunk)?;
                    }
                    Ok(written)
                }));
            }
            for handle in handles {
                match handle.join() {
                    Ok(Ok(n)) => total += n,
                    Ok(Err(err)) => {
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                    }
                    Err(_) => {
                        if first_error.is_none() {
                            first_error = Some(Error::Db("并行批量写：工作线程 panic".into()));
                        }
                    }
                }
            }
        });
        if let Some(err) = first_error {
            return Err(err);
        }
        Ok(Some(total))
    }

    /// 多行写入执行（按参数上限与批大小分块；供各模式复用）。
    fn exec_multi_write<F: BatchField>(
        &self,
        session: &mut dyn SqlSession,
        rows: &[&Vec<F>],
        columns: &[&str],
        batch: usize,
        mode: BatchWriteMode,
    ) -> Result<u64> {
        self.exec_multi_write_upsert(session, rows, columns, batch, mode, None)
    }

    /// 多行写入执行（可指定 Upsert 的「只更新列」）。
    fn exec_multi_write_upsert<F: BatchField>(
        &self,
        session: &mut dyn SqlSession,
        rows: &[&Vec<F>],
        columns: &[&str],
        batch: usize,
        mode: BatchWriteMode,
        update_only: Option<&[&str]>,
    ) -> Result<u64> {
        let max_params = self.dal.kind.max_statement_params();
        let per_statement = if max_params == 0 {
            batch
        } else {
            (max_params / columns.len()).clamp(1, batch)
        };
        // 原生批量插入优先（驱动声明该批能走时）：SurrealDB 的 WS `insert` RPC 实测写入吞吐是
        // `INSERT … VALUES` 文本的 4.4 倍（跳过 SurrealQL 文本解析）；多块时先试**多连接并行**
        // （SCHEMALESS 表实测 1→8 连接 71k→364k；SCHEMAFULL 表反而随连接数下降，故 worker 上限 4）。
        // 外层在事务里 / 池没空位 / 单块 → 自动退回串行。
        // 只在纯 Insert 且未指定 update_only 时走（Upsert/InsertIgnore/Replace 语义不同）。
        if mode == BatchWriteMode::Insert && update_only.is_none() {
            if let Some(affected) =
                self.try_parallel_native_insert(session, rows, columns, per_statement)?
            {
                return Ok(affected);
            }
            if let Some(affected) = self.try_native_insert(session, rows, columns, per_statement)? {
                return Ok(affected);
            }
        }
        let mut affected = 0u64;
        // 列 → 行内位置：同一批的行来自同一套字段（列集与顺序一致），
        // 只需按首行算一次位置，后续行按位置取值（原来每行每列都要线性比较一遍列名）。
        let Some(first) = rows.first() else {
            return Ok(0);
        };
        let positions: Vec<Option<usize>> = columns
            .iter()
            .map(|column| {
                (0..first.len()).find(|index| {
                    first
                        .get(*index)
                        .is_some_and(|(name, _)| name.eq_ignore_ascii_case(column))
                })
            })
            .collect();
        let aligned = rows.iter().all(|row| {
            !row.is_empty() && positions.iter().all(|p| p.is_some_and(|i| i < row.len()))
        });
        for chunk in rows.chunks(per_statement) {
            let sql = match (mode, update_only) {
                (BatchWriteMode::Upsert, Some(only)) => sqlbuild::multi_write_sql_upsert_named_with(
                    self.dal.kind,
                    self.table,
                    self.physical_name(),
                    columns,
                    chunk.len(),
                    Some(only),
                    &self.dal.sql_features(),
                )?,
                _ => sqlbuild::multi_write_sql_named_with(
                    self.dal.kind,
                    self.table,
                    self.physical_name(),
                    columns,
                    chunk.len(),
                    mode,
                    &self.dal.sql_features(),
                )?,
            };
            let mut params = Vec::with_capacity(chunk.len() * columns.len());
            if aligned {
                for row in chunk {
                    for position in &positions {
                        // `aligned` 已保证位置有效
                        if let Some((_, value)) = row.get(position.unwrap_or(0)) {
                            params.push(value.clone());
                        }
                    }
                }
            } else {
                // 防御路径：行内列集与首行不一致时按列名查找（缺失补 NULL）
                for row in chunk {
                    for column in columns {
                        params.push(row.find_value(column).cloned().unwrap_or(DbValue::Null));
                    }
                }
            }
            self.dal.log_sql(&sql);
            affected += session.execute_owned(&sql, params)?;
        }
        Ok(affected)
    }

    /// 多行 Upsert（可指定「只更新哪些列」）：脏列追踪的批量路径。
    ///
    /// `update_only = Some([..])` 时，冲突只更新这些列（插入仍写全列），
    /// 于是「脏列集合相同的行」可以合并成一条语句，而不用逐条 `find + update`。
    /// 方言不支持多行 Upsert 时返回 [`Error::Unsupported`]（调用方回退逐条）。
    pub(crate) fn write_batch_rows_upsert<F: BatchField>(
        &self,
        session: &mut dyn SqlSession,
        rows: &[&Vec<F>],
        update_only: Option<&[&str]>,
        batch_size: Option<usize>,
    ) -> Result<u64> {
        self.ensure_writable()?;
        // 服务端探测（同 `write_batch_rows_core`）：upsert 的默认批大小也按 wodenbase 探测结果。
        self.dal.ensure_server(session);
        let Some(first) = rows.first() else {
            return Ok(0);
        };
        if !self.dal.kind.supports_multi_upsert() {
            return Err(Error::Unsupported(format!(
                "{:?} 不支持多行 Upsert 批量写入",
                self.dal.kind
            )));
        }
        let batch = batch_size
            .unwrap_or_else(|| self.dal.default_insert_batch_size())
            .max(1);
        // 列集 = 首行列集；首行自增列为 0/缺失 → 整批排除自增列（对齐 C# `BuildInsertColumns`）
        let identity = self.table.identity().map(|c| c.name.clone());
        let drop_identity = identity.as_ref().is_some_and(|name| {
            first
                .find_value(name)
                .and_then(DbValue::as_i64)
                .unwrap_or(0)
                == 0
        });
        let columns: Vec<&str> = (0..first.len())
            .filter_map(|index| first.get(index))
            .map(|(name, _)| name)
            .filter(|name| {
                !(drop_identity
                    && identity
                        .as_deref()
                        .is_some_and(|id| name.eq_ignore_ascii_case(id)))
            })
            .collect();
        if columns.is_empty() {
            return Err(Error::Model(format!(
                "表 {} 的批量写入没有可写字段",
                self.table.name
            )));
        }
        let affected = self.exec_multi_write_upsert(
            session,
            rows,
            &columns,
            batch,
            BatchWriteMode::Upsert,
            update_only,
        )?;
        self.dal.invalidate_cache(self.physical_name());
        Ok(affected)
    }

    /// Upsert 的逐行回退（方言不支持多行 `On Conflict` 时）：查主键存在则更新、否则插入。
    fn upsert_rows_fallback<F: BatchField>(
        &self,
        session: &mut dyn SqlSession,
        rows: &[&Vec<F>],
    ) -> Result<u64> {
        let pks: Vec<String> = self
            .table
            .primary_keys()
            .iter()
            .map(|c| c.name.clone())
            .collect();
        if pks.is_empty() {
            return Err(Error::Model(format!(
                "表 {} 没有主键，无法批量 Upsert",
                self.table.name
            )));
        }
        let identity = self.table.identity().map(|c| c.name.clone());
        let mut affected = 0u64;
        for row in rows {
            let mut pk_values = Vec::with_capacity(pks.len());
            for pk in &pks {
                let value = row
                    .find_value(pk)
                    .cloned()
                    .ok_or_else(|| Error::Model(format!("批量 Upsert 行缺少主键列 {pk}")))?;
                pk_values.push(value);
            }
            let exists = self.find_by_pk(session, &pk_values)?.is_some();
            if exists {
                let sets: Vec<(&str, DbValue)> = (0..row.len())
                    .filter_map(|index| row.get(index))
                    .filter(|(k, _)| {
                        !pks.iter().any(|p| p.eq_ignore_ascii_case(k))
                            && !identity
                                .as_deref()
                                .is_some_and(|i| i.eq_ignore_ascii_case(k))
                    })
                    .map(|(k, v)| (k, v.clone()))
                    .collect();
                if !sets.is_empty() {
                    affected += self.update_by_pk(session, &sets, &pk_values)?;
                }
            } else {
                let fields: Vec<(&str, DbValue)> = (0..row.len())
                    .filter_map(|index| row.get(index))
                    .map(|(k, v)| (k, v.clone()))
                    .collect();
                let _ = self.insert_prepared(session, &fields)?;
                affected += 1;
            }
        }
        Ok(affected)
    }

    /// 按单列主键批量删除（主键 `IN` 分批；对应 C# `EntityExtension.Delete(list)` 的批量分支）。
    ///
    /// - `pk_field`：主键字段名（由实体层保证是单一主键）；
    /// - `values`：主键值列表（空返回 0；调用方应先过滤 `NULL` 值）；
    /// - `batch_size` 默认 [`crate::batch::DEFAULT_DELETE_BATCH_SIZE`] = 1000（对齐 C#）。
    pub fn delete_by_pk_values(
        &self,
        session: &mut dyn SqlSession,
        pk_field: &str,
        values: &[DbValue],
        batch_size: Option<usize>,
    ) -> Result<u64> {
        self.ensure_writable()?;
        if values.is_empty() {
            return Ok(0);
        }
        let batch = batch_size
            .unwrap_or(crate::batch::DEFAULT_DELETE_BATCH_SIZE)
            .max(1);
        let mut affected = 0u64;
        for chunk in values.chunks(batch) {
            let filter = Where::new().in_(pk_field, chunk.iter().cloned());
            affected += self.delete_where(session, &filter)?;
        }
        Ok(affected)
    }

    /// 分批删除（对应 C# `EntityPersistence.Delete(session, whereClause, maximumRows)`）：
    /// 每批最多 `batch_size` 行（默认 [`crate::batch::DEFAULT_DELETE_WHERE_BATCH_SIZE`] = 10000，
    /// 对齐 C# `Dal.GetBatchSize(10_000)`），批间按 `interval` 等待
    /// （`None` = [`crate::batch::DEFAULT_BATCH_INTERVAL_MS`] 100ms，对齐 C# `XCodeSetting.BatchInterval`；
    /// `Some(0)` = 不等待），避免一次性删除压垮数据库 IO。
    ///
    /// - 方言不支持分批删除时回退为一次性删除（与 C# 相同）；
    /// - `max_rows`：最多删除行数（`None`/`0` = 全部），达到后停止；
    /// - 批内语句不经过拦截器（与 C# 分批删除一致，直接执行 SQL）；返回实际删除行数。
    pub fn delete_where_batched(
        &self,
        session: &mut dyn SqlSession,
        filter: &Where,
        batch_size: Option<usize>,
        max_rows: Option<u64>,
        interval: Option<Duration>,
    ) -> Result<u64> {
        self.ensure_writable()?;
        let batch = batch_size
            .unwrap_or(crate::batch::DEFAULT_DELETE_WHERE_BATCH_SIZE)
            .max(1);
        let wait = interval
            .unwrap_or_else(|| Duration::from_millis(crate::batch::DEFAULT_BATCH_INTERVAL_MS));
        let max = max_rows.unwrap_or(0);
        let mut total = 0u64;
        loop {
            let size = if max > 0 {
                batch.min((max - total) as usize)
            } else {
                batch
            };
            if size == 0 {
                break;
            }
            let Some((sql, params)) = sqlbuild::delete_batched_sql_named(
                self.dal.kind,
                self.physical_name(),
                filter,
                size,
            ) else {
                // 方言不支持分批删除：回退一次性删除
                return self.delete_where(session, filter);
            };
            self.dal.log_sql(&sql);
            let rows = session.execute_owned(&sql, params)?;
            total += rows;
            if rows < size as u64 {
                break;
            }
            if max > 0 && total >= max {
                break;
            }
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
        self.dal.invalidate_cache(self.physical_name());
        Ok(total)
    }

    /// 按主键查找（主键值按 `TableMeta::primary_keys()` 顺序传入）。
    ///
    /// 表带 `DataScale="timeShard:..."` 且**主键为雪花 Id** 时自动路由到对应分表
    /// （无法从主键推时间时按模型默认表查，与 C# 一致）。
    pub fn find_by_pk(
        &self,
        session: &mut dyn SqlSession,
        pk: &[DbValue],
    ) -> Result<Option<DbRow>> {
        if let Some(spec) = self.shard_spec().cloned()
            && let Ok(shard) = self.auto_shard_model(&spec, None, pk)
        {
            return Ok(self
                .run_on_shard(session, &shard, false, |table, session| {
                    table.find_by_pk_single(session, pk)
                })?
                .flatten());
        }
        self.find_by_pk_single(session, pk)
    }

    /// 按主键查找（**单表**实现）。
    pub(crate) fn find_by_pk_single(
        &self,
        session: &mut dyn SqlSession,
        pk: &[DbValue],
    ) -> Result<Option<DbRow>> {
        let filter = self.pk_filter(pk)?;
        let query = Query::new().filter(filter).take(1);
        let (sql, params) =
            sqlbuild::select_sql_named(self.dal.kind, self.table, self.physical_name(), &query);
        self.dal.log_sql(&sql);
        let set = session.query_owned(&sql, params)?;
        Ok(set.rows.into_iter().next())
    }

    /// 按主键更新，返回受影响行数。
    ///
    /// 表带 `DataScale="timeShard:..."` 时**自动按分表路由**（分片字段优先取 `sets`，
    /// 其次按雪花主键解析；目标分表不存在时返回 0，不建表）。
    pub fn update_by_pk(
        &self,
        session: &mut dyn SqlSession,
        sets: &[(&str, DbValue)],
        pk: &[DbValue],
    ) -> Result<u64> {
        if let Some(spec) = self.shard_spec().cloned() {
            return self.update_by_pk_auto_sharded(session, &spec, sets, pk);
        }
        self.update_by_pk_single(session, sets, pk)
    }

    /// 按主键更新（**单表**实现）。
    pub(crate) fn update_by_pk_single(
        &self,
        session: &mut dyn SqlSession,
        sets: &[(&str, DbValue)],
        pk: &[DbValue],
    ) -> Result<u64> {
        self.ensure_writable()?;
        let pk_names = self.pk_names();
        if pk_names.len() != pk.len() {
            return Err(Error::Model(format!(
                "表 {} 主键需要 {} 个值，实际传入 {} 个",
                self.table.name,
                pk_names.len(),
                pk.len()
            )));
        }
        // 拦截器刷新审计字段（对应实体拦截器 OnValid）；未启用拦截器时走借用快路
        let (sql, params) = if crate::interceptor::has_registered() {
            let values = crate::interceptor::prepare(
                self.table,
                crate::interceptor::DataMethod::Update,
                sets,
            );
            sqlbuild::update_by_pk_sql_owned_named(
                self.dal.kind,
                self.table,
                self.physical_name(),
                values,
                &pk_names,
                pk,
                &[],
            )?
        } else {
            sqlbuild::update_by_pk_sql_named(
                self.dal.kind,
                self.table,
                self.physical_name(),
                sets,
                &pk_names,
                pk,
                &[],
            )?
        };
        self.dal.log_sql(&sql);
        let affected = session.execute_owned(&sql, params)?;
        if affected > 0 {
            // 写入使缓存失效（对应 DH.NCode：任何添删改都让缓存马上过期）
            self.dal.invalidate_cache(self.physical_name());
        }
        Ok(affected)
    }

    /// 按主键更新（**静态列名**版本；有拦截器时用 Cow 列名，零列名分配）。
    ///
    /// 供实体层（列名来自 `rcodegen` 的 `'static` 字面量）使用；无拦截器时直接走借用快路。
    pub fn update_by_pk_static(
        &self,
        session: &mut dyn SqlSession,
        sets: &[(&'static str, DbValue)],
        pk: &[DbValue],
    ) -> Result<u64> {
        if !crate::interceptor::has_registered() {
            return self.update_by_pk_single(session, sets, pk);
        }
        self.ensure_writable()?;
        let pk_names = self.pk_names();
        if pk_names.len() != pk.len() {
            return Err(Error::Model(format!(
                "表 {} 主键需要 {} 个值，实际传入 {} 个",
                self.table.name,
                pk_names.len(),
                pk.len()
            )));
        }
        let values = crate::interceptor::prepare_static(
            self.table,
            crate::interceptor::DataMethod::Update,
            sets,
        );
        let (sql, params) = sqlbuild::update_by_pk_sql_owned_named(
            self.dal.kind,
            self.table,
            self.physical_name(),
            values,
            &pk_names,
            pk,
            &[],
        )?;
        self.dal.log_sql(&sql);
        let affected = session.execute_owned(&sql, params)?;
        if affected > 0 {
            self.dal.invalidate_cache(self.physical_name());
        }
        Ok(affected)
    }

    /// 条件更新（静态列名版本；语义同 [`TableRef::update_if`]）。
    pub fn update_if_static(
        &self,
        session: &mut dyn SqlSession,
        sets: &[(&'static str, DbValue)],
        pk: &[DbValue],
        expected: &[(&str, DbValue)],
    ) -> Result<u64> {
        if !crate::interceptor::has_registered() {
            return self.update_if(session, sets, pk, expected);
        }
        self.ensure_writable()?;
        if sets.is_empty() {
            return Err(Error::Argument("条件更新至少需要一个待更新字段".into()));
        }
        if self.shard_spec().is_some() {
            return Err(Error::Unsupported(format!(
                "表 {} 是分表，条件更新请用具体分表句柄",
                self.table.name
            )));
        }
        let pk_names = self.pk_names();
        if pk_names.len() != pk.len() {
            return Err(Error::Model(format!(
                "表 {} 主键需要 {} 个值，实际传入 {} 个",
                self.table.name,
                pk_names.len(),
                pk.len()
            )));
        }
        let values = crate::interceptor::prepare_static(
            self.table,
            crate::interceptor::DataMethod::Update,
            sets,
        );
        let (sql, params) = sqlbuild::update_by_pk_sql_owned_named(
            self.dal.kind,
            self.table,
            self.physical_name(),
            values,
            &pk_names,
            pk,
            expected,
        )?;
        self.dal.log_sql(&sql);
        let affected = session.execute_owned(&sql, params)?;
        // 冲突也要失效缓存（同 update_if，否则重试会一直读旧值）
        self.dal.invalidate_cache(self.physical_name());
        Ok(affected)
    }

    /// 插入一行（静态列名版本；有拦截器时 Cow 零列名分配）。
    pub fn insert_static(
        &self,
        session: &mut dyn SqlSession,
        fields: &[(&'static str, DbValue)],
    ) -> Result<i64> {
        if !crate::interceptor::has_registered() || self.shard_spec().is_some() {
            return self.insert(session, fields);
        }
        self.ensure_writable()?;
        let values = crate::interceptor::prepare_static(
            self.table,
            crate::interceptor::DataMethod::Insert,
            fields,
        );
        let (sql, params) = sqlbuild::insert_sql_owned_named(
            self.dal.kind,
            self.table,
            self.physical_name(),
            values,
        )?;
        self.execute_insert_sql(session, sql, params)
    }

    /// 按条件更新（`UPDATE ... SET ... WHERE ...`，一条语句改多行），返回受影响行数。
    ///
    /// 对应 C# `EntityPersistence.Update` 的"按条件改同值"用法（批量改状态、批量打标等）：
    /// 比逐行 `update_by_pk` 少 N-1 次往返。**不同行不同值仍请用 `update_batch`（逐条）**。
    ///
    /// - 视图表拒绝（与其它写操作一致）；
    /// - 拦截器按 `Update` 刷新审计字段；
    /// - 空条件会更新全表，请先用 [`Where::is_empty`] 防护（与 `delete_where` 同规矩）。
    pub fn update_where(
        &self,
        session: &mut dyn SqlSession,
        sets: &[(&str, DbValue)],
        filter: &Where,
    ) -> Result<u64> {
        self.ensure_writable()?;
        if sets.is_empty() {
            return Err(Error::Argument("按条件更新至少需要一个待更新字段".into()));
        }
        let values =
            crate::interceptor::prepare(self.table, crate::interceptor::DataMethod::Update, sets);
        let (sql, params) = sqlbuild::update_sql_owned_named(
            self.dal.kind,
            self.table,
            self.physical_name(),
            values,
            filter,
        )?;
        self.dal.log_sql(&sql);
        let affected = session.execute_owned(&sql, params)?;
        if affected > 0 {
            self.dal.invalidate_cache(self.physical_name());
        }
        Ok(affected)
    }

    /// **条件更新（CAS / 乐观锁）**：仅当库内 `expected` 各列仍等于给定旧值时才写入 `sets`。
    ///
    /// 一条 `UPDATE ... SET ... WHERE 主键 AND 列=旧值` 完成“检查 + 更新”，
    /// 多应用共享同一张表时用它防止把旧值覆盖到别的系统刚写入的数据上
    /// （见 `docs/使用规范.md` §4.5）。
    ///
    /// - 返回受影响行数：`1` = 成功；`0` = 主键不存在**或**任一期望列已被修改（统一视为冲突）；
    /// - `expected` 传**读取时的旧值**（不是“实体当前值”）；空时等价 [`TableRef::update_by_pk`]；
    /// - **零额外往返、零新线程**：条件与 `SET` 在同一条语句里；参数比 `update_by_pk` 多
    ///   `expected.len()` 个，`sets`/`expected` 均为借用切片；
    /// - 冲突（0 行）时**也会失效本表缓存**：否则调用方重试会继续命中旧缓存、永远冲突；
    /// - 分表（`DataScale="timeShard:..."`）表请用具体分表句柄调用（本方法不做自动路由）；
    /// - 视图/仅插入表拒绝。
    pub fn update_if(
        &self,
        session: &mut dyn SqlSession,
        sets: &[(&str, DbValue)],
        pk: &[DbValue],
        expected: &[(&str, DbValue)],
    ) -> Result<u64> {
        self.ensure_writable()?;
        if sets.is_empty() {
            return Err(Error::Argument("条件更新至少需要一个待更新字段".into()));
        }
        if self.shard_spec().is_some() {
            return Err(Error::Unsupported(format!(
                "表 {} 是分表，条件更新请用具体分表句柄",
                self.table.name
            )));
        }
        let pk_names = self.pk_names();
        if pk_names.len() != pk.len() {
            return Err(Error::Model(format!(
                "表 {} 主键需要 {} 个值，实际传入 {} 个",
                self.table.name,
                pk_names.len(),
                pk.len()
            )));
        }
        // 拦截器刷新审计字段（对应实体拦截器 OnValid）；未启用拦截器时走借用快路
        let (sql, params) = if crate::interceptor::has_registered() {
            let values = crate::interceptor::prepare(
                self.table,
                crate::interceptor::DataMethod::Update,
                sets,
            );
            sqlbuild::update_by_pk_sql_owned_named(
                self.dal.kind,
                self.table,
                self.physical_name(),
                values,
                &pk_names,
                pk,
                expected,
            )?
        } else {
            sqlbuild::update_by_pk_sql_named(
                self.dal.kind,
                self.table,
                self.physical_name(),
                sets,
                &pk_names,
                pk,
                expected,
            )?
        };
        self.dal.log_sql(&sql);
        let affected = session.execute_owned(&sql, params)?;
        // 成功 → 本进程缓存过期；冲突（0 行）→ 说明本进程读到的值已过期，同样必须失效，
        // 否则调用方重读会继续命中旧缓存、永远冲突。
        self.dal.invalidate_cache(self.physical_name());
        Ok(affected)
    }

    /// 按主键删除，返回受影响行数。
    ///
    /// 表带 `DataScale="timeShard:..."` 时**自动按分表路由**（按雪花主键解析时间；
    /// 目标分表不存在时返回 0）。
    pub fn delete_by_pk(&self, session: &mut dyn SqlSession, pk: &[DbValue]) -> Result<u64> {
        if let Some(spec) = self.shard_spec().cloned() {
            return self.delete_by_pk_auto_sharded(session, &spec, pk);
        }
        self.delete_by_pk_single(session, pk)
    }

    /// 按主键删除（**单表**实现）。
    pub(crate) fn delete_by_pk_single(
        &self,
        session: &mut dyn SqlSession,
        pk: &[DbValue],
    ) -> Result<u64> {
        let filter = self.pk_filter(pk)?;
        self.delete_where_single(session, &filter)
    }

    /// 按唯一键查一行（**小表自动走整表缓存，零 SQL**）。
    ///
    /// 与 [`Entity::find_cached_by`](crate::Entity::find_cached_by) 同一套语义，供
    /// **手写结构体 + 表级 API** 的消费方使用（不依赖对象实体）：
    /// - 表行数 < `Model.xml` 的 `MaxCacheCount` → 整表缓存内存匹配（字符串忽略大小写）；
    /// - 否则退化为 `WHERE ... LIMIT 1`。
    ///
    /// 返回 `None` 表示没查到（或缓存里没有匹配项）。
    pub fn find_cached_by(
        &self,
        dal: &Dal,
        session: &mut dyn SqlSession,
        key: &[(&str, DbValue)],
    ) -> Result<Option<crate::session::DbRow>> {
        if key.is_empty() {
            return Err(Error::Argument("按唯一键查询至少需要一个键".into()));
        }
        let max = self.table.max_cache_count;
        if max > 0 && dal.cached_count(&self.table.name, session)? < i64::from(max) {
            let cache = dal.entity_cache(&self.table.name)?;
            let rows = cache.entities(dal, session)?;
            for row in rows.iter() {
                if key.iter().all(|(column, value)| {
                    crate::entity::row_value_matches(row.get_by_name(column), value)
                }) {
                    return Ok(Some(row.clone()));
                }
            }
            return Ok(None);
        }
        let mut filter = Where::new();
        for (column, value) in key {
            filter = filter.eq(*column, value.clone());
        }
        let set = self.query(session, &Query::new().filter(filter).take(1))?;
        Ok(set.rows.into_iter().next())
    }

    /// **原子累加**（对应 DH.NCode 的 `AdditionalFields` / `Count = Count + n` 语义）。
    ///
    /// 由数据库在一条语句内完成「读-加-写」，并发安全、不会丢更新；
    /// 比「读出实体 → 改值 → Save」少一次查询且无并发风险。
    ///
    /// - `deltas`：累加列与增量（必须是数值列；空则报错）；
    /// - `filter`：条件（通常传主键；为空即全表，慎用）。
    ///
    /// 拦截器仍会补 `UpdateTime`（普通赋值），写入后相关缓存失效。
    pub fn increment(
        &self,
        session: &mut dyn SqlSession,
        deltas: &[(&str, DbValue)],
        filter: &Where,
    ) -> Result<u64> {
        self.ensure_writable()?;
        if deltas.is_empty() {
            return Err(Error::Argument("原子累加至少需要一个累加字段".into()));
        }
        // 拦截器会把 `UpdateTime` 之类补进待写列；它们应作为「普通赋值」而非累加
        let prepared =
            crate::interceptor::prepare(self.table, crate::interceptor::DataMethod::Update, deltas);
        let names: Vec<String> = deltas.iter().map(|(n, _)| n.to_string()).collect();
        let (delta_values, assign_values): (Vec<_>, Vec<_>) = prepared
            .into_iter()
            .partition(|(name, _)| names.iter().any(|n| n.eq_ignore_ascii_case(name)));
        let (sql, params) = sqlbuild::increment_sql_owned_named(
            self.dal.kind,
            self.table,
            self.physical_name(),
            delta_values,
            assign_values,
            filter,
        )?;
        self.dal.log_sql(&sql);
        let affected = session.execute_owned(&sql, params)?;
        if affected > 0 {
            self.dal.invalidate_cache(self.physical_name());
        }
        Ok(affected)
    }

    /// **按主键原子累加**（[`TableRef::increment`] 的便捷版）。
    pub fn increment_by_pk(
        &self,
        session: &mut dyn SqlSession,
        pk: &[DbValue],
        deltas: &[(&str, DbValue)],
    ) -> Result<u64> {
        let filter = self.pk_filter(pk)?;
        self.increment(session, deltas, &filter)
    }

    /// **按业务唯一键批量 Upsert**：一条语句写入多行，冲突时更新（外部唯一键不是自增主键）。
    ///
    /// 典型场景：设备在线表「一台设备一行」——表主键是自增 `Id`，业务唯一键是 `DeviceId`
    /// （模型里已声明唯一索引）。心跳聚合后按 `DeviceId` 批量写入即可，无需先查再插/改。
    ///
    /// 方言差异：
    /// - SQLite / DuckDB / PostgreSQL：`INSERT ... ON CONFLICT (指定列) DO UPDATE SET 列=excluded.列`；
    /// - MySQL：`INSERT ... ON DUPLICATE KEY UPDATE 列=VALUES(列)`（命中外键的任意唯一键）。
    ///
    /// # 参数
    /// - `session`：会话。
    /// - `columns`：插入列（所有行共用）；自增列应放在列集里并传 `DbValue::Null` 或 0，
    ///   或干脆不包含（推荐，让数据库生成）。
    /// - `conflict_columns`：冲突判定列（通常是唯一索引列，如 `DeviceId`）。
    /// - `increment_columns`：冲突时**累加**而不是覆盖的列（如 `Pings`），传空 = 全部覆盖。
    /// - `rows`：每行的值，顺序与 `columns` 一致。
    ///
    /// **创建审计列（`CreateTime` / `CreateUser` / `CreateUserID`）永远不会被冲突更新覆盖**
    /// ——与 `TimeInterceptor` 的更新语义一致：创建列只写一次，更新只刷新 `Update*`。
    /// - `batch_size`：单条语句的最大行数（`None` = 500）。
    ///
    /// # 返回值
    /// 受影响行数合计。
    pub fn upsert_batch_by_unique(
        &self,
        session: &mut dyn SqlSession,
        columns: &[&str],
        conflict_columns: &[&str],
        increment_columns: &[&str],
        rows: &[Vec<DbValue>],
        batch_size: Option<usize>,
    ) -> Result<u64> {
        self.ensure_writable()?;
        if columns.is_empty() || rows.is_empty() {
            return Err(Error::Argument("批量 Upsert 至少需要一个列与一行".into()));
        }
        if conflict_columns.is_empty() {
            return Err(Error::Argument("批量 Upsert 必须指定冲突列".into()));
        }
        let default_batch = self.dal.default_insert_batch_size();
        // 与 `write_batch` 同口径：先取方言默认批大小，再按单语句参数上限收紧
        // （列多时 500 行也可能超 SQLite 的 32766 参数上限）
        let max_params = self.dal.kind.max_statement_params();
        let per_statement = if max_params == 0 {
            default_batch
        } else {
            (max_params / columns.len().max(1)).max(1)
        };
        let batch = batch_size
            .unwrap_or_else(|| default_batch.min(per_statement))
            .max(1);
        let mut affected = 0u64;
        for chunk in rows.chunks(batch) {
            if let Some(bad) = chunk.iter().find(|row| row.len() != columns.len()) {
                return Err(Error::Argument(format!(
                    "批量 Upsert 行值个数 {} 与列数 {} 不一致",
                    bad.len(),
                    columns.len()
                )));
            }
            let sql = sqlbuild::multi_write_sql_upsert_by_named_with(
                self.dal.kind,
                self.table,
                self.physical_name(),
                columns,
                conflict_columns,
                increment_columns,
                chunk.len(),
                None,
                &self.dal.sql_features(),
            )?;
            let mut params: Vec<DbValue> = Vec::with_capacity(chunk.len() * columns.len());
            for row in chunk {
                params.extend(row.iter().cloned());
            }
            self.dal.log_sql(&sql);
            affected += session.execute_owned(&sql, params)?;
        }
        if affected > 0 {
            self.dal.invalidate_cache(self.physical_name());
        }
        Ok(affected)
    }

    /// **批量按主键更新**：一条 `UPDATE` 更新多行（`SET 列 = CASE 主键 WHEN ? THEN ? ... END`）。
    ///
    /// 用途：把 N 条 `UPDATE` 合成 1 条语句——在 MySQL/PostgreSQL 等网络库上，
    /// 往返次数从 N 降到 1（往返是这类库的主要成本）；心跳/状态类高频写入的批量落库入口。
    ///
    /// 约束：
    /// - 表必须有**单列主键**（复合主键请逐行调用 [`TableRef::update_by_pk`]）；
    /// - `columns` 是所有行共用的列集，`rows` 每行为 `(主键值, 各列值)`，值顺序与 `columns` 一致；
    /// - 不经过拦截器（调用方需要的话自行把 `UpdateTime` 放进 `columns`）。
    ///
    /// # 参数
    /// - `session`：会话。
    /// - `columns`：待更新列（所有行共用）。
    /// - `rows`：`(主键值, 各列值)` 列表（不能为空）。
    ///
    /// # 返回值
    /// 受影响行数。
    pub fn update_batch_by_pk(
        &self,
        session: &mut dyn SqlSession,
        columns: &[&str],
        rows: &[(DbValue, Vec<DbValue>)],
    ) -> Result<u64> {
        self.ensure_writable()?;
        if columns.is_empty() || rows.is_empty() {
            return Err(Error::Argument("批量更新至少需要一个列与一行".into()));
        }
        let pks = self.table.primary_keys();
        if pks.len() != 1 {
            return Err(Error::Model(format!(
                "表 {} 批量按主键更新要求单列主键（当前 {} 列）",
                self.table.name,
                pks.len()
            )));
        }
        let pk_name = self.table.effective_column_name(pks[0]);
        // **必须分片**（2026-10-29 实测，两条都是硬约束）：
        //
        // 1. **参数上限**：参数数 = `行数 × 列数 × 2 + 行数`。SQLite 的
        //    `SQLITE_MAX_VARIABLE_NUMBER` 实测为 32766（3 列 6000 行 = 30000 参数 OK，
        //    8000 行 = 40000 参数报 `too many SQL variables`），MySQL 协议是 65535。
        //    不分片时一次超限 = **整批失败**（调用方的整个落库窗口都会回滚）。
        // 2. **复杂度是 O(行数²)**：`UPDATE t SET c = CASE pk WHEN ? THEN ? ... END WHERE pk IN (...)`
        //    对 WHERE 命中的**每一行**都要遍历整条 CASE 链。实测（SQLite 本机、3 列）：
        //    分片 500 → 1 万行 67.7ms；不切分的单条 5000 行 → 1030ms。
        //    分片越小越快，500 是实测的合适值（9 列时参数 9500，远低于上限）。
        const CHUNK: usize = 500;
        let mut affected = 0u64;
        for chunk in rows.chunks(CHUNK) {
            let (sql, params) = sqlbuild::update_batch_by_pk_sql_named(
                self.dal.kind,
                self.table,
                self.physical_name(),
                columns,
                pk_name,
                chunk,
            )?;
            self.dal.log_sql(&sql);
            affected += session.execute_owned(&sql, params)?;
        }
        if affected > 0 {
            self.dal.invalidate_cache(self.physical_name());
        }
        Ok(affected)
    }

    /// **原子累加 + 普通赋值混合更新**：`SET 累加列 = 累加列 + n, 赋值列 = ?`（一条语句）。
    ///
    /// 用于「计数与快照一起写」的场景（例如心跳：`Pings = Pings + 1` 与内存/CPU 指标同句写入），
    /// 相比先 [`TableRef::update_where`] 再 [`TableRef::increment`] **少一次数据库往返**——
    /// 在 MySQL/PostgreSQL 这类网络库上，一次往返通常就是整次写入的主要成本。
    ///
    /// 语义说明：
    /// - 数据库在一条语句内完成「读-加-写」，并发安全、不会丢计数；
    /// - 因累加列必然改变取值，**受影响行数 > 0 即代表目标行存在**（MySQL 默认只回报"实际改变"的行），
    ///   调用方可用它替代"先查是否存在"；
    /// - 拦截器补的 `UpdateTime` 仍按普通赋值处理。
    ///
    /// # 参数
    /// - `session`：会话。
    /// - `deltas`：累加列与增量（不能为空）。
    /// - `assigns`：普通赋值列（可为空）。
    /// - `filter`：条件（通常传主键或索引列）。
    ///
    /// # 返回值
    /// 受影响行数。
    pub fn increment_with(
        &self,
        session: &mut dyn SqlSession,
        deltas: &[(&str, DbValue)],
        assigns: &[(&str, DbValue)],
        filter: &Where,
    ) -> Result<u64> {
        self.ensure_writable()?;
        if deltas.is_empty() {
            return Err(Error::Argument("原子累加至少需要一个累加字段".into()));
        }
        let mut fields: Vec<(&str, DbValue)> = Vec::with_capacity(deltas.len() + assigns.len());
        fields.extend_from_slice(deltas);
        fields.extend_from_slice(assigns);
        let prepared = crate::interceptor::prepare(
            self.table,
            crate::interceptor::DataMethod::Update,
            &fields,
        );
        let names: Vec<String> = deltas.iter().map(|(n, _)| n.to_string()).collect();
        let (delta_values, assign_values): (Vec<_>, Vec<_>) = prepared
            .into_iter()
            .partition(|(name, _)| names.iter().any(|n| n.eq_ignore_ascii_case(name)));
        let (sql, params) = sqlbuild::increment_sql_owned_named(
            self.dal.kind,
            self.table,
            self.physical_name(),
            delta_values,
            assign_values,
            filter,
        )?;
        self.dal.log_sql(&sql);
        let affected = session.execute_owned(&sql, params)?;
        if affected > 0 {
            self.dal.invalidate_cache(self.physical_name());
        }
        Ok(affected)
    }

    /// 自然键 upsert：按 `keys` 查行（取主键），命中则 `update_by_pk` 更新 `values`，
    /// 未命中则插入 `keys + values + insert_extra`（`insert_extra` 为“仅插入”初值列，
    /// 如统计计数置零；更新路径不碰这些列）；返回是否为插入（true = 新增）。
    ///
    /// `keys` 不得为空（空键会退化为“取首行更新”的危险语义，直接拒绝）。
    pub fn upsert_by_key(
        &self,
        session: &mut dyn SqlSession,
        keys: &[(&str, DbValue)],
        values: &[(&str, DbValue)],
        insert_extra: &[(&str, DbValue)],
    ) -> Result<bool> {
        if keys.is_empty() {
            return Err(Error::Argument("自然键不能为空".into()));
        }
        let mut filter = Where::new();
        for (name, value) in keys {
            filter = filter.eq(*name, value.clone());
        }
        let found = self.query(session, &Query::new().column("Id").filter(filter).take(1))?;
        if let Some(row) = found.first() {
            let id = row
                .get_by_name("Id")
                .and_then(|v| v.as_i64())
                .unwrap_or_default();
            self.update_by_pk(session, values, &[id.into()])?;
            Ok(false)
        } else {
            // 合并插入字段：keys + values + insert_extra，**同名列只保留先出现者**
            // （优先级 keys > values > insert_extra）。
            //
            // 必须去重：调用方常在 `values` 里已提供某列（如代理注册时上报的
            // `DefaultPassword`），同时又在 `insert_extra` 里给了该列的仅插入初值，
            // 不去重会生成 `INSERT INTO t (.., X, .., X) VALUES (..)`，
            // MySQL 报 1110 `Column 'X' specified twice`、SQLite 报 duplicate column name。
            fn push_unique<'a>(
                fields: &mut Vec<(&'a str, DbValue)>,
                name: &'a str,
                value: &DbValue,
            ) {
                if !fields.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)) {
                    fields.push((name, value.clone()));
                }
            }
            let mut fields: Vec<(&str, DbValue)> =
                Vec::with_capacity(keys.len() + values.len() + insert_extra.len());
            for (name, value) in keys {
                push_unique(&mut fields, name, value);
            }
            for (name, value) in values {
                push_unique(&mut fields, name, value);
            }
            for (name, value) in insert_extra {
                push_unique(&mut fields, name, value);
            }
            self.insert(session, &fields)?;
            Ok(true)
        }
    }

    /// 按条件删除，返回受影响行数（空条件会清空全表，请先用 [`Where::is_empty`] 防护）。
    ///
    /// 对应 C# `Entity.Delete(Expression)`；表带 `DataScale="timeShard:..."` 时**自动按分表路由**
    /// （语义见 [`crate::shards`]）。
    pub fn delete_where(&self, session: &mut dyn SqlSession, filter: &Where) -> Result<u64> {
        if let Some(spec) = self.shard_spec().cloned() {
            return self.delete_sharded(session, &crate::shards::policy_of(&spec), filter);
        }
        self.delete_where_single(session, filter)
    }

    /// 按条件删除（**单表**实现；分表引擎内部直接调用，不再分流）。
    pub(crate) fn delete_where_single(
        &self,
        session: &mut dyn SqlSession,
        filter: &Where,
    ) -> Result<u64> {
        self.ensure_writable()?;
        // 拦截器通知（对应 OnValid/Delete；默认拦截器不处理删除，保留扩展点）
        let mut notify: Vec<(String, DbValue)> = Vec::new();
        crate::interceptor::apply_registered(
            self.table,
            crate::interceptor::DataMethod::Delete,
            &mut notify,
        );
        let (sql, params) = sqlbuild::delete_sql_named(self.dal.kind, self.physical_name(), filter);
        self.dal.log_sql(&sql);
        let affected = session.execute_owned(&sql, params)?;
        if affected > 0 {
            // 写入使缓存失效（对应 DH.NCode：任何添删改都让缓存马上过期）
            self.dal.invalidate_cache(self.physical_name());
        }
        Ok(affected)
    }

    // ── wodenbase 扩展：`INSERT / UPDATE / DELETE ... RETURNING` ─────────────────────
    //
    // wodenbase 走 MySQL 协议族，但带 PostgreSQL 18 风格的 DML `RETURNING`：写语句在同一次往返里
    // 返回写后 / 写前（`OLD.列` / `NEW.列`）的行。普通 MySQL / MariaDB 没有该语法，
    // 调用会明确报 `Error::Unsupported`（不静默退化）。

    /// 拼 ` RETURNING <列…>` 子句（`returning` 为空 = `RETURNING *`；列名按方言引用）。
    fn returning_clause(&self, returning: &[&str]) -> String {
        if returning.is_empty() {
            return " RETURNING *".to_string();
        }
        let mut out = String::from(" RETURNING ");
        for (i, col) in returning.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&self.dal.kind.quote(col));
        }
        out
    }

    /// 校验服务端支持 DML `RETURNING`（wodenbase 扩展），不支持立刻报错。
    fn ensure_returning(&self, session: &mut dyn SqlSession) -> Result<()> {
        self.dal.ensure_server(session);
        if self.dal.sql_features().dml_returning {
            return Ok(());
        }
        let server = self
            .dal
            .server_info()
            .map(|info| info.label())
            .unwrap_or_else(|| "未探测".to_string());
        Err(Error::Unsupported(format!(
            "RETURNING 需要 wodenbase 服务端（当前：{server}）；普通 MySQL / MariaDB 不支持该语法"
        )))
    }

    /// 仅 wodenbase：`INSERT ... RETURNING` —— 一次往返拿回写入后的行（自增列、默认值、生成列等）。
    ///
    /// - `returning` 为空 = `RETURNING *`；
    /// - 审计列拦截器与 [`TableRef::insert`] 一致；写入后同样失效实体缓存；
    /// - 非 wodenbase 服务端返回 `Error::Unsupported`。
    pub fn insert_returning(
        &self,
        session: &mut dyn SqlSession,
        fields: &[(&str, DbValue)],
        returning: &[&str],
    ) -> Result<RowSet> {
        self.ensure_writable()?;
        self.ensure_returning(session)?;
        let values =
            crate::interceptor::prepare(self.table, crate::interceptor::DataMethod::Insert, fields);
        let (mut sql, params) =
            sqlbuild::insert_sql_owned_named(self.dal.kind, self.table, self.physical_name(), values)?;
        sql.push_str(&self.returning_clause(returning));
        self.dal.log_sql(&sql);
        let set = session.query_owned(&sql, params)?;
        self.dal.invalidate_cache(self.physical_name());
        Ok(set)
    }

    /// 仅 wodenbase：`UPDATE ... WHERE ... RETURNING` —— 一次往返拿回被改后的行。
    ///
    /// `returning` 为空 = `RETURNING *`；审计列拦截器与 [`TableRef::update_where`] 一致。
    pub fn update_where_returning(
        &self,
        session: &mut dyn SqlSession,
        sets: &[(&str, DbValue)],
        filter: &Where,
        returning: &[&str],
    ) -> Result<RowSet> {
        self.ensure_writable()?;
        if sets.is_empty() {
            return Err(Error::Argument("按条件更新至少需要一个待更新字段".into()));
        }
        self.ensure_returning(session)?;
        let values =
            crate::interceptor::prepare(self.table, crate::interceptor::DataMethod::Update, sets);
        let (mut sql, params) = sqlbuild::update_sql_owned_named(
            self.dal.kind,
            self.table,
            self.physical_name(),
            values,
            filter,
        )?;
        sql.push_str(&self.returning_clause(returning));
        self.dal.log_sql(&sql);
        let set = session.query_owned(&sql, params)?;
        self.dal.invalidate_cache(self.physical_name());
        Ok(set)
    }

    /// 仅 wodenbase：`DELETE ... WHERE ... RETURNING` —— 一次往返拿回被删掉的行（`OLD` 镜像）。
    ///
    /// `returning` 为空 = `RETURNING *`。
    pub fn delete_where_returning(
        &self,
        session: &mut dyn SqlSession,
        filter: &Where,
        returning: &[&str],
    ) -> Result<RowSet> {
        self.ensure_writable()?;
        self.ensure_returning(session)?;
        let (mut sql, params) = sqlbuild::delete_sql_named(self.dal.kind, self.physical_name(), filter);
        sql.push_str(&self.returning_clause(returning));
        self.dal.log_sql(&sql);
        let set = session.query_owned(&sql, params)?;
        self.dal.invalidate_cache(self.physical_name());
        Ok(set)
    }

    /// 主键是否存在。
    pub fn exists_by_pk(&self, session: &mut dyn SqlSession, pk: &[DbValue]) -> Result<bool> {
        Ok(self.find_by_pk(session, pk)?.is_some())
    }

    /// 按保存模式保存一行数据（对齐 C# `Entity.Save(SaveModes)` 的核心语义）。
    ///
    /// - [`crate::data_access::SaveModes::Insert`]：直接插入；
    /// - [`crate::data_access::SaveModes::Upsert`]：主键已存在则按主键更新，否则插入；
    /// - [`crate::data_access::SaveModes::InsertIgnore`]：主键已存在则忽略（返回 0）；
    /// - [`crate::data_access::SaveModes::Replace`]：主键已存在则先删除再插入。
    ///
    /// **`fields` 直接作为 `SET` 的列集**：只想改少数列就只传这些列；传全字段即整行覆盖
    /// （多个应用共享同一张表时，传全字段会把旧值写回——见 `docs/使用规范.md` §4.5）。
    ///
    /// 非插入模式下 `fields` 必须包含全部主键列；写入路径中的拦截器刷新与缓存失效由
    /// [`TableRef::insert`]/[`TableRef::update_by_pk`]/[`TableRef::delete_by_pk`] 各自处理。
    /// <param name="session">数据库会话</param>
    /// <param name="fields">字段值集合</param>
    /// <param name="mode">保存模式</param>
    /// <returns>受影响行数</returns>
    pub fn save(
        &self,
        session: &mut dyn SqlSession,
        fields: &[(&str, DbValue)],
        mode: crate::data_access::SaveModes,
    ) -> Result<u64> {
        use crate::data_access::SaveModes;
        if mode == SaveModes::Insert {
            self.insert(session, fields)?;
            return Ok(1);
        }

        let pk = self.pk_values_from_fields(fields)?;
        match mode {
            SaveModes::Insert => unreachable!(),
            SaveModes::Upsert => {
                if self.exists_by_pk(session, &pk)? {
                    self.update_by_pk(session, fields, &pk)
                } else {
                    self.insert(session, fields)?;
                    Ok(1)
                }
            }
            SaveModes::InsertIgnore => {
                if self.exists_by_pk(session, &pk)? {
                    Ok(0)
                } else {
                    self.insert(session, fields)?;
                    Ok(1)
                }
            }
            SaveModes::Replace => {
                if self.exists_by_pk(session, &pk)? {
                    self.delete_by_pk(session, &pk)?;
                }
                self.insert(session, fields)?;
                Ok(1)
            }
        }
    }

    /// 从字段集中按主键顺序提取主键值（缺失时报错）。
    fn pk_values_from_fields(&self, fields: &[(&str, DbValue)]) -> Result<Vec<DbValue>> {
        let keys = self.table.primary_keys();
        if keys.is_empty() {
            return Err(Error::Model(format!(
                "表 {} 没有主键，无法按主键保存",
                self.table.name
            )));
        }
        let mut values = Vec::with_capacity(keys.len());
        for key in keys.iter() {
            let value = fields
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(&key.name))
                .map(|(_, value)| value.clone());
            match value {
                Some(v) => values.push(v),
                None => {
                    return Err(Error::Argument(format!(
                        "表 {} 缺少主键列 {} 的值",
                        self.table.name, key.name
                    )));
                }
            }
        }
        Ok(values)
    }

    /// 统计行数（表带 `DataScale="timeShard:..."` 时自动跨分表统计）。
    pub fn count(&self, session: &mut dyn SqlSession, filter: Option<&Where>) -> Result<i64> {
        if let Some(spec) = self.shard_spec().cloned() {
            return self.count_sharded(session, &crate::shards::policy_of(&spec), filter);
        }
        self.count_single(session, filter)
    }

    /// 统计行数（**单表**实现）。
    pub(crate) fn count_single(
        &self,
        session: &mut dyn SqlSession,
        filter: Option<&Where>,
    ) -> Result<i64> {
        let (sql, params) = sqlbuild::count_sql_named(self.dal.kind, self.physical_name(), filter);
        self.dal.log_sql(&sql);
        let set = session.query_owned(&sql, params)?;
        Ok(set
            .first()
            .and_then(|r| r.get(0))
            .and_then(DbValue::as_i64)
            .unwrap_or(0))
    }

    /// 查询（表带 `DataScale="timeShard:..."` 时自动跨分表查询 + 跨表续页）。
    pub fn query(&self, session: &mut dyn SqlSession, query: &Query) -> Result<RowSet> {
        if let Some(spec) = self.shard_spec().cloned() {
            return self.query_sharded(session, &crate::shards::policy_of(&spec), query);
        }
        self.query_single(session, query)
    }

    /// 分页查询 + 总数（“不满页免 COUNT”）。
    ///
    /// `query` 只提供要查的列与排序（过滤由 `filter` 传入，page/page_size 由本方法设置）；
    /// 返回 `(本页结果集, 总数)`。
    ///
    /// **不满页免 COUNT**：本页没装满（且不是第 2+ 页的空页）时，offset 之前各页都是满的 →
    /// 总数 = `(page-1)*page_size + 本页行数`，不用再扫一遍 `COUNT(*)`
    /// （InnoDB 的 `COUNT(*)` 是索引全扫、不存行数）；满页 / 翻过尾页的空页仍走 `count`，总数精确。
    pub fn query_page(
        &self,
        session: &mut dyn SqlSession,
        query: Query,
        filter: &Where,
        page: usize,
        page_size: usize,
    ) -> Result<(RowSet, i64)> {
        let page = page.max(1);
        let page_size = page_size.max(1);
        let query = query.filter(filter.clone()).page(page, page_size);
        let rows = self.query(session, &query)?;
        let got = rows.rows.len();
        let total = if got < page_size && (page == 1 || got > 0) {
            ((page - 1) * page_size + got) as i64
        } else {
            self.count(session, Some(filter))?
        };
        Ok((rows, total))
    }

    /// 查询（**单表**实现）。
    pub(crate) fn query_single(
        &self,
        session: &mut dyn SqlSession,
        query: &Query,
    ) -> Result<RowSet> {
        let (sql, params) =
            sqlbuild::select_sql_named(self.dal.kind, self.table, self.physical_name(), query);
        self.dal.log_sql(&sql);
        session.query_owned(&sql, params)
    }

    /// 主键物理列名（按模型顺序；数量与值列表对齐）。
    fn pk_names(&self) -> Vec<&str> {
        self.table
            .columns
            .iter()
            .filter(|column| column.primary_key)
            .map(|column| self.table.effective_column_name(column))
            .collect()
    }

    /// 组装主键过滤条件。
    fn pk_filter(&self, pk: &[DbValue]) -> Result<Where> {
        let keys = self.table.primary_keys();
        if keys.is_empty() {
            return Err(Error::Model(format!(
                "表 {} 没有主键，无法按主键操作",
                self.table.name
            )));
        }
        if keys.len() != pk.len() {
            return Err(Error::Model(format!(
                "表 {} 主键需要 {} 个值，实际传入 {} 个",
                self.table.name,
                keys.len(),
                pk.len()
            )));
        }

        let mut filter = Where::new();
        for (key, value) in keys.iter().zip(pk.iter()) {
            filter = filter.eq(key.name.clone(), value.clone());
        }
        Ok(filter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_1089_prefix_fallback_only_touches_prefix() {
        // 多列索引里每个 (191) 都去掉；没有前缀的原样返回（调用方据此不重试）
        let sql = "CREATE UNIQUE INDEX `ix` ON `T` (`A`(191), `B`(191))";
        assert_eq!(
            strip_mysql_index_prefix(sql),
            "CREATE UNIQUE INDEX `ix` ON `T` (`A`, `B`)"
        );
        let plain = "CREATE INDEX `i` ON `T` (`A`)";
        assert_eq!(strip_mysql_index_prefix(plain), plain);

        // 只认 1089；1064 语法错、1170 TEXT 无前缀都必须照常抛出
        assert!(is_prefix_key_too_long(&Error::Db(
            "ERROR 1089 Incorrect prefix key".into()
        )));
        assert!(!is_prefix_key_too_long(&Error::Db(
            "ERROR 1064 You have an error in your SQL syntax".into()
        )));
        assert!(!is_prefix_key_too_long(&Error::Db(
            "ERROR 1170 BLOB/TEXT column used in key specification without a key length".into()
        )));
    }

    /// 1071（索引键超过行格式上限）与 1089（前缀比列长）是两回事：
    /// 前者靠「放开行格式」自愈，后者靠「去掉前缀」，识别错了就会拿到错误的兜底动作。
    #[test]
    fn mysql_1071_key_length_recognized_separately_from_1089() {
        let e1071 = Error::Db(
            "ERROR 1071 (42000): Specified key was too long; max key length is 767 bytes".into(),
        );
        assert!(is_key_length_exceeded(&e1071));
        assert!(!is_prefix_key_too_long(&e1071));

        let e1089 = Error::Db("ERROR 1089 Incorrect prefix key".into());
        assert!(is_prefix_key_too_long(&e1089));
        assert!(!is_key_length_exceeded(&e1089));

        // 别的错误不能被当成 1071（否则会去 ALTER 行格式，白改一张表）
        assert!(!is_key_length_exceeded(&Error::Db(
            "ERROR 1062 Duplicate entry 'a' for key 'ix'".into()
        )));
    }

    const MODEL: &str = r#"<EntityModel><Tables><Table Name="Order" TableName="DH_Order" Description="订单">
      <Columns>
        <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
        <Column Name="Code" DataType="String" Length="50" />
        <Column Name="Status" DataType="Int32" />
        <Column Name="CreateTime" DataType="DateTime" />
      </Columns>
      <Indexes><Index Columns="Code" Unique="True" /></Indexes>
    </Table></Tables></EntityModel>"#;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let stamp = chrono::Local::now()
            .format("%H%M%S%.6f")
            .to_string()
            .replace('.', "");
        let dir =
            std::env::temp_dir().join(format!("rcode-{}-{}-{name}", std::process::id(), stamp));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 连接串里的引号值：口令带 `;` / `"` / 首尾空格时必须原样读回。
    ///
    /// 这一条对应急救场景：同一份连接串 C#（`MySql.Data` 支持引号值）连得上，
    /// 而这边把 `Pwd="a;b"` 硬切成 `Pwd="a` + `b"` → 口令错 → `ERROR 1045`。
    #[test]
    fn connection_string_quoted_values_roundtrip() {
        // 口令含分号：必须靠引号才能保住
        let cs = ConnectionString::parse(
            "Server=h;Port=3306;Database=d;Uid=u;Pwd=\"a;b\";Provider=MySQL",
        );
        assert_eq!(cs.get("pwd"), Some("a;b"));
        assert_eq!(cs.get("database"), Some("d"));
        assert_eq!(cs.kind().unwrap(), DatabaseKind::MySql);

        // 字面双引号：`""` → `"`
        let cs = ConnectionString::parse("Server=h;Pwd=\"a\"\"b\";Provider=MySQL");
        assert_eq!(cs.get("pwd"), Some("a\"b"));

        // 单引号同样生效；首尾空格保留
        let cs = ConnectionString::parse("Server=h;Pwd=' pa ss ';Provider=MySQL");
        assert_eq!(cs.get("pwd"), Some(" pa ss "));

        // 值里含 `=`：只在第一个 `=` 处切分
        let cs = ConnectionString::parse("Server=h;Pwd=a=b=c;Provider=MySQL");
        assert_eq!(cs.get("pwd"), Some("a=b=c"));

        // 组装时自动加引号，再解析必须等价
        let mut cs = ConnectionString::parse("Server=h;Port=3306;Provider=MySQL");
        cs.set("Pwd", "a;b\"c d");
        let text = cs.to_connection_string();
        assert!(text.contains("Pwd="), "键名保持原样：{text}");
        let back = ConnectionString::parse(&text);
        assert_eq!(back.get("pwd"), Some("a;b\"c d"));

        // 普通值不受影响（不加多余引号）
        let plain = ConnectionString::parse("Server=h;Pwd=123456;Provider=MySQL");
        assert_eq!(plain.get("pwd"), Some("123456"));
        assert!(plain.to_connection_string().contains("Pwd=123456"));
    }

    #[test]
    fn connection_string_parsing() {
        let cs = ConnectionString::parse(
            "Data Source=..\\..\\Data\\DG.db;ShowSql=false;Provider=SQLite",
        );        assert_eq!(cs.kind().unwrap(), DatabaseKind::Sqlite);
        assert_eq!(cs.data_source(), Some("..\\..\\Data\\DG.db"));
        assert!(!cs.show_sql());
        assert_eq!(cs.get("PROVIDER"), Some("SQLite"));

        let cs = ConnectionString::parse(
            "Server=localhost;Port=3307;Database=mes;Uid=root;Pwd=123456;provider=mysql",
        );
        assert_eq!(cs.kind().unwrap(), DatabaseKind::MySql);

        // 无 provider 但后缀为 .db → SQLite
        let cs = ConnectionString::parse("Data Source=demo.sqlite");
        assert_eq!(cs.kind().unwrap(), DatabaseKind::Sqlite);

        // 无法识别时给出明确错误
        assert!(ConnectionString::parse("Server=x").kind().is_err());
    }

    /// DDL 的「目标状态已达成」错误必须被识别（并发启动时另一个进程先做了）。
    ///
    /// 回归点：2026-11-06 现场多个服务同时启动，`sync_schema` 在
    /// `1060 Duplicate column / 1061 Duplicate key / 1091 Can't DROP` 处中断，
    /// 后面的表/列本轮全部不再同步。这些错误码应视为幂等、继续往下走。
    #[test]
    fn idempotent_ddl_errors_are_recognized() {
        for code in ["1060", "1061", "1091", "1050"] {
            let err = Error::Db(format!(
                "MySQL 错误：MySqlError {{ ERROR {code} (42000): ... }}"
            ));
            assert!(is_idempotent_ddl_error(&err), "{code} 应视为幂等");
        }
        assert!(!is_idempotent_ddl_error(&Error::Db(
            "MySQL 错误：MySqlError { ERROR 1146 (42S02): Table 'x' doesn't exist }".into()
        )));
        assert!(!is_idempotent_ddl_error(&Error::Model("x".into())));
    }

    /// `query_page`：不满页免 COUNT 仍得精确总数；满页 / 翻过尾页仍走 count。
    #[test]
    fn query_page_shortcuts_count_and_stays_exact() {
        let dir = temp_dir("query-page");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());
        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();
        dal.sync_schema().unwrap();
        {
            let mut session = dal.open_session().unwrap();
            let table = dal.table("Order").unwrap();
            let now = chrono::Local::now().naive_local();
            for (i, code) in ["C1", "C2", "C3", "C4", "C5"].iter().enumerate() {
                let status = if i < 3 { 1i32 } else { 2i32 };
                table
                    .insert(
                        session.as_mut(),
                        &[
                            ("Code", (*code).into()),
                            ("Status", status.into()),
                            ("CreateTime", now.into()),
                        ],
                    )
                    .unwrap();
            }
        }
        let mut session = dal.open_session().unwrap();
        let table = dal.table("Order").unwrap();
        let filter = Where::new().eq("Status", 1);
        let base = || Query::new().column("Code").order_by("Id", true);

        // 第 1 页不满一页（3 条 < 10）→ 总数由 offset 推出
        let (rows, total) = table
            .query_page(session.as_mut(), base(), &filter, 1, 10)
            .unwrap();
        assert_eq!(total, 3);
        assert_eq!(rows.rows.len(), 3);
        // Id 倒序（后插的 C3 在前）
        assert_eq!(rows.rows[0].text("Code"), "C3");

        // 满页（2 条 == page_size）→ 走 count
        let (rows, total) = table
            .query_page(session.as_mut(), base(), &filter, 1, 2)
            .unwrap();
        assert_eq!(total, 3);
        assert_eq!(rows.rows.len(), 2);

        // 翻过尾页（第 3 页 0 行）→ 必须走 count，不能把总数错算成 offset=4
        let (rows, total) = table
            .query_page(session.as_mut(), base(), &filter, 3, 2)
            .unwrap();
        assert_eq!(total, 3, "翻过尾页仍得精确总数");
        assert!(rows.rows.is_empty());

        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_schema_creates_and_extends() {
        let dir = temp_dir("sync");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());

        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();
        let report = dal.sync_schema().unwrap();
        assert_eq!(report.created_tables, vec!["DH_Order"]);
        assert!(report.added_columns.is_empty());

        // 再次同步应无变更
        assert!(dal.sync_schema().unwrap().is_empty());

        // 模型新增一列 → 补列
        let mut model = EntityModel::parse(MODEL).unwrap();
        model.tables[0].columns.push(crate::model::ColumnMeta {
            name: "Remark".into(),
            column_name: None,
            data_type: crate::types::DataType::String,
            raw_type: None,
            vector_type: None,
            length: 100,
            precision: 0,
            scale: 0,
            identity: false,
            primary_key: false,
            master: false,
            nullable: true,
            default_value: None,
            description: String::new(),
            enum_type: None,
            data_scale: None,
            map: None,
            show_in: None,
            model: None,
            category: None,
            item_type: None,
            using_cache: None,
            extra: Vec::new(),
        });
        let dal2 = Dal::open_with_model(&conn, model).unwrap();
        let report = dal2.sync_schema().unwrap();
        assert_eq!(
            report.added_columns,
            vec![("DH_Order".to_string(), "Remark".to_string())]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 两表模型：`DH_Dup.Code` 要唯一索引；`DH_Extra` 用来验证「失败表不挡后面建表」。
    const MODEL_PARTIAL: &str = r#"<EntityModel><Tables>
      <Table Name="Dup" TableName="DH_Dup">
        <Columns>
          <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
          <Column Name="Code" DataType="String" Length="50" />
        </Columns>
        <Indexes><Index Columns="Code" Unique="True" /></Indexes>
      </Table>
      <Table Name="Extra" TableName="DH_Extra">
        <Columns>
          <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
          <Column Name="Name" DataType="String" Length="50" />
        </Columns>
      </Table>
      </Tables></EntityModel>"#;

    /// **单表失败不中断整轮**（2026-11-25 生产现场）：
    /// 线上 `Device.Mac` 有重复值，模型又要求唯一索引 → `CREATE UNIQUE INDEX` 报 `ERROR 1062`；
    /// 旧实现用 `?` 直接中断整轮，导致排在后面的 `Hlk_DeviceMigration(Cfg)` 永远建不出来
    /// （用户口径：C# 版能自动建表，设备表数据本身也正常，只是索引不满足模型）。
    /// 现在：失败表只记 `notes`，其余缺表照建。
    #[test]
    fn sync_schema_isolates_per_table_failures() {
        let dir = temp_dir("partial");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());
        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL_PARTIAL).unwrap()).unwrap();

        // 手工建 DH_Dup（**不带**唯一索引）并写入重复 Code；DH_Extra 保持缺失。
        {
            let mut s = dal.open_session().unwrap();
            s.execute(
                "CREATE TABLE DH_Dup (Id INTEGER PRIMARY KEY AUTOINCREMENT, Code TEXT)",
                &[],
            )
            .unwrap();
            s.execute("INSERT INTO DH_Dup (Code) VALUES ('44:45:39:44:30:31')", &[])
                .unwrap();
            s.execute("INSERT INTO DH_Dup (Code) VALUES ('44:45:39:44:30:31')", &[])
                .unwrap();
        }

        let report = dal
            .sync_schema()
            .expect("单表失败不应让整轮同步报错");
        assert!(
            report.notes.iter().any(|n| n.contains("DH_Dup")),
            "notes 应指向失败的表：{:?}",
            report.notes
        );
        assert!(
            report.created_tables.iter().any(|t| t == "DH_Extra"),
            "后面的缺表应继续建：{:?}",
            report.created_tables
        );
        // 重复数据下唯一索引确实不存在（没有建成功）
        {
            let mut s = dal.open_session().unwrap();
            let rs = s
                .query(
                    "SELECT name FROM sqlite_master WHERE type='index' AND name LIKE '%DH_Dup%'",
                    &[],
                )
                .unwrap();
            assert!(
                rs.rows.is_empty(),
                "重复数据下不应存在 DH_Dup 的索引：{:?}",
                rs.rows
            );
        }

        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 唯一索引建不了时**恢复被删掉的普通索引**：不能让「普通→唯一」升级半途失败
    /// 把表上的索引弄没了（性能倒退且没人知道）。
    #[test]
    fn sync_schema_restores_plain_index_when_unique_fails() {
        let dir = temp_dir("restore-idx");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());
        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL_PARTIAL).unwrap()).unwrap();

        {
            let mut s = dal.open_session().unwrap();
            s.execute(
                "CREATE TABLE DH_Dup (Id INTEGER PRIMARY KEY AUTOINCREMENT, Code TEXT)",
                &[],
            )
            .unwrap();
            // 同名普通索引（与模型升唯一时目标名一致）
            s.execute("CREATE INDEX ix_DH_Dup_Code ON DH_Dup (Code)", &[])
                .unwrap();
            s.execute("INSERT INTO DH_Dup (Code) VALUES ('dup')", &[])
                .unwrap();
            s.execute("INSERT INTO DH_Dup (Code) VALUES ('dup')", &[])
                .unwrap();
        }

        let report = dal.sync_schema().expect("单表失败不应让整轮同步报错");
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains("已恢复普通索引")),
            "应说明已恢复普通索引：{:?}",
            report.notes
        );
        {
            let mut s = dal.open_session().unwrap();
            let rs = s
                .query(
                    "SELECT name, sql FROM sqlite_master WHERE type='index' AND name='ix_DH_Dup_Code'",
                    &[],
                )
                .unwrap();
            assert_eq!(rs.rows.len(), 1, "普通索引应被恢复：{:?}", rs.rows);
            let sql = rs.rows[0]
                .get_by_name("sql")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            assert!(
                !sql.to_uppercase().contains("UNIQUE"),
                "恢复的必须是普通索引：{sql}"
            );
        }

        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_schema_adds_missing_index() {
        let dir = temp_dir("index");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());

        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();
        dal.sync_schema().unwrap();

        // 手动删掉索引后再次同步：应补建
        let mut session = dal.open_session().unwrap();
        session
            .execute("DROP INDEX \"ix_DH_Order_Code\"", &[])
            .unwrap();
        drop(session);

        let report = dal.sync_schema().unwrap();
        assert_eq!(
            report.added_indexes,
            vec![("DH_Order".to_string(), "ix_DH_Order_Code".to_string())]
        );

        // 再次同步无变更
        assert!(dal.sync_schema().unwrap().is_empty());

        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_by_key_inserts_then_updates() {
        let dir = temp_dir("upsert");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());
        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();
        dal.sync_schema().unwrap();

        let mut session = dal.open_session().unwrap();
        let table = dal.table("Order").unwrap();
        let now = chrono::Local::now().naive_local();

        // 首次：插入（CreateTime 为“仅插入”初值列）
        let keys: [(&str, DbValue); 1] = [("Code", "A001".into())];
        assert!(
            table
                .upsert_by_key(
                    session.as_mut(),
                    &keys,
                    &[("Status", 1i32.into())],
                    &[("CreateTime", now.into())],
                )
                .unwrap()
        );

        // 再次：更新（不新增行；insert_extra 不参与更新）
        let later = now + chrono::Duration::seconds(5);
        assert!(
            !table
                .upsert_by_key(
                    session.as_mut(),
                    &keys,
                    &[("Status", 2i32.into())],
                    &[("CreateTime", later.into())],
                )
                .unwrap()
        );
        let rows = table
            .query(
                session.as_mut(),
                &Query::new().filter(Where::new().eq("Code", "A001")),
            )
            .unwrap();
        assert_eq!(rows.len(), 1, "自然键不应产生重复行");
        assert_eq!(
            rows.rows[0].get_by_name("Status").and_then(|v| v.as_i32()),
            Some(2)
        );
        assert_eq!(
            rows.rows[0]
                .get_by_name("CreateTime")
                .and_then(|v| v.as_datetime()),
            Some(now),
            "insert_extra 不应在更新时被覆盖"
        );

        // 空自然键：直接拒绝
        assert!(
            table
                .upsert_by_key(session.as_mut(), &[], &[], &[])
                .is_err()
        );

        drop(session);
        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_by_key_dedupes_columns_between_values_and_insert_extra() {
        // 回归：values 与 insert_extra 出现同名列（代理注册上报 DefaultPassword 的场景）
        // 曾生成重复列名，MySQL 报 `1110 Column 'X' specified twice`。
        let dir = temp_dir("upsert-dup");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());
        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();
        dal.sync_schema().unwrap();

        let mut session = dal.open_session().unwrap();
        let table = dal.table("Order").unwrap();
        let keys: [(&str, DbValue); 1] = [("Code", "B001".into())];
        // Status 同时出现在 values 与 insert_extra：应只插入一次，且保留 values 的值
        assert!(
            table
                .upsert_by_key(
                    session.as_mut(),
                    &keys,
                    &[("Status", 7i32.into())],
                    &[
                        ("Status", 0i32.into()),
                        ("CreateTime", chrono::Local::now().naive_local().into())
                    ],
                )
                .unwrap()
        );
        let rows = table
            .query(
                session.as_mut(),
                &Query::new().filter(Where::new().eq("Code", "B001")),
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows.rows[0].get_by_name("Status").and_then(|v| v.as_i32()),
            Some(7),
            "values 应优先于 insert_extra 的仅插入初值"
        );

        drop(session);
        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_schema_reports_and_exports_alter() {
        let dir = temp_dir("diff");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());

        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();

        // 全新建库：缺表，导出建表 + 建索引脚本
        let diff = dal.diff_schema().unwrap();
        assert_eq!(diff.missing_tables, vec!["DH_Order"]);
        assert!(diff.alter_sql.iter().any(|s| s.starts_with("CREATE TABLE")));
        assert!(
            diff.alter_sql
                .iter()
                .any(|s| s.starts_with("CREATE UNIQUE INDEX"))
        );

        // 同步后无差异
        dal.sync_schema().unwrap();
        let diff = dal.diff_schema().unwrap();
        assert!(diff.is_empty(), "同步后应无差异：{diff:?}");

        // 手工制造差异：删索引、加多余列、加多余表
        let mut session = dal.open_session().unwrap();
        session
            .execute("DROP INDEX \"ix_DH_Order_Code\"", &[])
            .unwrap();
        session
            .execute("ALTER TABLE \"DH_Order\" ADD COLUMN \"Extra\" text", &[])
            .unwrap();
        session
            .execute("CREATE TABLE \"DH_Other\" (\"X\" int)", &[])
            .unwrap();
        drop(session);

        let diff = dal.diff_schema().unwrap();
        assert_eq!(
            diff.missing_indexes,
            vec![("DH_Order".to_string(), "ix_DH_Order_Code".to_string())]
        );
        assert_eq!(
            diff.extra_columns,
            vec![("DH_Order".to_string(), "Extra".to_string())]
        );
        assert_eq!(diff.extra_tables, vec!["DH_Other"]);
        assert!(
            diff.alter_sql
                .iter()
                .any(|s| s.contains("CREATE UNIQUE INDEX"))
        );

        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_schema_detects_type_mismatch() {
        const MODEL2: &str = r#"<EntityModel><Tables><Table Name="T2" TableName="DH_T2">
          <Columns>
            <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
            <Column Name="Code" DataType="String" Length="50" />
          </Columns>
        </Table></Tables></EntityModel>"#;

        let dir = temp_dir("diff-type");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());

        // 手工建一张与模型类型不符的表（Code 为 int，模型为 nvarchar(50)）
        let setup = Dal::open(&conn).unwrap();
        let mut session = setup.open_session().unwrap();
        session
            .execute(
                "CREATE TABLE \"DH_T2\" (\"Id\" integer PRIMARY KEY AUTOINCREMENT, \"Code\" int)",
                &[],
            )
            .unwrap();
        drop(session);
        setup.clear_pool();
        drop(setup);

        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL2).unwrap()).unwrap();
        let diff = dal.diff_schema().unwrap();
        assert_eq!(diff.type_mismatches.len(), 1, "{diff:?}");
        let m = &diff.type_mismatches[0];
        assert_eq!(m.table, "DH_T2");
        assert_eq!(m.column, "Code");
        assert_eq!(m.expected, "nvarchar(50)");
        // 注意：SQLite 的 pragma_table_info 会把声明类型规范化为大写（int → INT）
        assert!(m.actual.eq_ignore_ascii_case("int"), "diff={diff:?}");
        // 类型差异只报告，不生成 ALTER
        assert!(diff.alter_sql.is_empty());

        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 测试用列定义（只关心类型与长度）。
    fn col_meta(data_type: crate::types::DataType, length: i32) -> ColumnMeta {
        ColumnMeta {
            name: "Code".into(),
            column_name: None,
            data_type,
            raw_type: None,
            vector_type: None,
            length,
            precision: 0,
            scale: 0,
            identity: false,
            primary_key: false,
            master: false,
            nullable: true,
            default_value: None,
            description: String::new(),
            enum_type: None,
            data_scale: None,
            map: None,
            show_in: None,
            model: None,
            category: None,
            item_type: None,
            using_cache: None,
            extra: Vec::new(),
        }
    }

    /// 测试用列目录信息。
    fn col_info(raw_type: &str, data_type: crate::types::DataType, length: i32) -> ColumnInfo {
        ColumnInfo {
            name: "Code".into(),
            raw_type: raw_type.into(),
            data_type,
            length,
            precision: 0,
            scale: 0,
            identity: false,
            primary_key: false,
            nullable: true,
            default_value: None,
            description: String::new(),
        }
    }

    #[test]
    fn string_length_change_rules() {
        let dir = temp_dir("len-rules");
        let db = dir.join("test.db");
        let dal = Dal::open(&format!("Data Source={};Provider=SQLite", db.display())).unwrap();
        let s = crate::types::DataType::String;

        // 扩大：On 档即可执行
        assert_eq!(
            dal.string_length_change(&col_meta(s, 100), &col_info("nvarchar(20)", s, 20)),
            Some((100, 20, true))
        );
        // 缩窄：仅 Full 档
        assert_eq!(
            dal.string_length_change(&col_meta(s, 20), &col_info("nvarchar(100)", s, 100)),
            Some((20, 100, false))
        );
        // 模型未声明长度（0）→ XCode 默认 50 → 相对 varchar(100) 是缩窄
        assert_eq!(
            dal.string_length_change(&col_meta(s, 0), &col_info("nvarchar(100)", s, 100)),
            Some((50, 100, false))
        );
        // 显式 Text（-1）→ 不限长
        assert_eq!(
            dal.string_length_change(&col_meta(s, -1), &col_info("nvarchar(100)", s, 100)),
            Some((0, 100, false))
        );
        // 两侧都是大文本 → 长度无意义，忽略
        assert_eq!(
            dal.string_length_change(&col_meta(s, 0), &col_info("text", s, 0)),
            None
        );
        // 库侧 text/ntext/sysname 白名单 → 忽略
        assert_eq!(
            dal.string_length_change(&col_meta(s, 5000), &col_info("text", s, 0)),
            None
        );
        assert_eq!(
            dal.string_length_change(&col_meta(s, 50), &col_info("ntext", s, 0)),
            None
        );
        // 长度相同 / 非字符串列不参与
        assert_eq!(
            dal.string_length_change(&col_meta(s, 50), &col_info("nvarchar(50)", s, 50)),
            None
        );
        assert_eq!(
            dal.string_length_change(
                &col_meta(crate::types::DataType::Int32, 0),
                &col_info("int", crate::types::DataType::Int32, 0)
            ),
            None
        );

        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_schema_aligns_string_length_by_mode() {
        const M3: &str = r#"<EntityModel><Tables><Table Name="T3" TableName="DH_T3">
          <Columns>
            <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
            <Column Name="Code" DataType="String" Length="100" />
          </Columns>
        </Table></Tables></EntityModel>"#;

        let dir = temp_dir("len-sync");

        // ① 库中 Code 为 nvarchar(20)，模型要求 100 → 放宽：On 档即尝试（SQLite 不支持 ALTER COLUMN，落 notes）
        let db = dir.join("widen.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());
        {
            let setup = Dal::open(&conn).unwrap();
            let mut session = setup.open_session().unwrap();
            session
                .execute(
                    "CREATE TABLE \"DH_T3\" (\"Id\" integer PRIMARY KEY AUTOINCREMENT, \"Code\" nvarchar(20))",
                    &[],
                )
                .unwrap();
            drop(session);
            setup.clear_pool();
            drop(setup);
        }
        let dal = Dal::open_with_model(&conn, EntityModel::parse(M3).unwrap()).unwrap();
        let diff = dal.diff_schema().unwrap();
        assert_eq!(diff.length_mismatches.len(), 1, "{diff:?}");
        let m = &diff.length_mismatches[0];
        assert_eq!(
            (m.expected, m.actual, m.widening),
            (100, 20, true),
            "{diff:?}"
        );
        let report = dal.sync_schema().unwrap();
        assert!(
            report.notes.iter().any(|n| n.contains("长度 20 → 100")),
            "On 档应尝试放宽长度：{report:?}"
        );
        dal.clear_pool();
        drop(dal);

        // ② 反方向（库 300、模型 100）= 缩窄：On 档跳过（无 note），Full 档才处理
        let db = dir.join("narrow.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());
        {
            let setup = Dal::open(&conn).unwrap();
            let mut session = setup.open_session().unwrap();
            session
                .execute(
                    "CREATE TABLE \"DH_T3\" (\"Id\" integer PRIMARY KEY AUTOINCREMENT, \"Code\" nvarchar(300))",
                    &[],
                )
                .unwrap();
            drop(session);
            setup.clear_pool();
            drop(setup);
        }
        let dal = Dal::open_with_model(&conn, EntityModel::parse(M3).unwrap()).unwrap();
        let diff = dal.diff_schema().unwrap();
        assert_eq!(diff.length_mismatches.len(), 1, "{diff:?}");
        assert!(!diff.length_mismatches[0].widening, "{diff:?}");
        let report = dal.sync_schema().unwrap();
        assert!(report.notes.is_empty(), "On 档不应缩窄列长度：{report:?}");
        assert!(report.is_empty(), "{report:?}");
        dal.clear_pool();
        drop(dal);

        // ③ Full 档：缩窄会尝试执行（SQLite 不支持 ALTER COLUMN → 落 notes 提示人工处理）
        let conn = format!(
            "Data Source={};Provider=SQLite;Migration=Full",
            dir.join("narrow.db").display()
        );
        let dal = Dal::open_with_model(&conn, EntityModel::parse(M3).unwrap()).unwrap();
        assert_eq!(dal.migration(), Migration::Full);
        let report = dal.sync_schema().unwrap();
        assert!(
            report.notes.iter().any(|n| n.contains("长度 300 → 100")),
            "Full 档应处理缩窄：{report:?}"
        );
        dal.clear_pool();
        drop(dal);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 精度/小数位差异判定（纯函数，覆盖放宽/缩窄/无差异/不归本函数四类）。
    #[test]
    fn precision_change_rules() {
        use crate::types::DataType;
        // datetime → datetime(3)：放宽（`On` 档即自动执行）
        assert_eq!(
            precision_change_of(DataType::DateTime, "datetime(3)", "datetime", 0, 0),
            Some(("datetime(3)".into(), "datetime".into(), true))
        );
        // datetime(3) → datetime：缩窄（仅 Full 档）
        assert_eq!(
            precision_change_of(DataType::DateTime, "datetime", "datetime(3)", 0, 0),
            Some(("datetime".into(), "datetime(3)".into(), false))
        );
        // 无差异
        assert_eq!(
            precision_change_of(DataType::DateTime, "datetime(3)", "datetime(3)", 0, 0),
            None
        );
        assert_eq!(
            precision_change_of(DataType::DateTime, "datetime", "datetime", 0, 0),
            None
        );
        // decimal：精度与小数位均放大 → 放宽
        assert_eq!(
            precision_change_of(DataType::Decimal, "decimal(18,4)", "decimal(18,2)", 18, 2),
            Some(("decimal(18,4)".into(), "decimal(18,2)".into(), true))
        );
        // 只加整数位 → 放宽
        assert_eq!(
            precision_change_of(DataType::Decimal, "decimal(20,2)", "decimal(18,2)", 18, 2),
            Some(("decimal(20,2)".into(), "decimal(18,2)".into(), true))
        );
        // 小数位变小 → 缩窄（可能截断小数）
        assert_eq!(
            precision_change_of(DataType::Decimal, "decimal(18,1)", "decimal(18,2)", 18, 2),
            Some(("decimal(18,1)".into(), "decimal(18,2)".into(), false))
        );
        // 精度升、小数位降 → 仍属缩窄（不因“某一项变大”就算放宽）
        assert_eq!(
            precision_change_of(DataType::Decimal, "decimal(20,1)", "decimal(18,2)", 18, 2),
            Some(("decimal(20,1)".into(), "decimal(18,2)".into(), false))
        );
        assert_eq!(
            precision_change_of(DataType::Decimal, "decimal(18,2)", "decimal(18,2)", 18, 2),
            None
        );
        // 字符串/二进制不归本函数（走 string_length_change / type_mismatches）
        assert_eq!(
            precision_change_of(DataType::String, "varchar(100)", "varchar(20)", 0, 0),
            None
        );
    }

    /// 类型文本括号参数解析。
    #[test]
    fn type_params_parse_bracket_arguments() {
        assert_eq!(type_params("datetime(3)"), vec![3]);
        assert_eq!(type_params("decimal(18,2)"), vec![18, 2]);
        assert_eq!(type_params("datetime"), Vec::<i32>::new());
        assert_eq!(type_params("DECIMAL( 20 , 6 )"), vec![20, 6]);
    }

    /// `SchemaDiff::column_changes` 必须与三个兼容视图**同源一致**：
    /// 检测只有一处（`classify_column_change`）、执行只有一处（`apply_column_changes`）。
    /// 以后再加一类列差异如果只加视图不加统一列表，本用例会失败。
    #[test]
    fn column_changes_is_the_single_source_of_truth() {
        const M4: &str = r#"<EntityModel><Tables><Table Name="T4" TableName="DH_T4">
          <Columns>
            <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
            <Column Name="Code" DataType="String" Length="50" />
            <Column Name="Flag" DataType="String" Length="10" />
          </Columns>
        </Table></Tables></EntityModel>"#;

        let dir = temp_dir("column-changes");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());
        // Code：库 20、模型 50 → 长度放宽；Flag：库 int、模型 nvarchar(10) → 类型差异
        {
            let setup = Dal::open(&conn).unwrap();
            let mut session = setup.open_session().unwrap();
            session
                .execute(
                    "CREATE TABLE \"DH_T4\" (\"Id\" integer PRIMARY KEY AUTOINCREMENT, \
                     \"Code\" nvarchar(20), \"Flag\" int)",
                    &[],
                )
                .unwrap();
            drop(session);
            setup.clear_pool();
            drop(setup);
        }

        let dal = Dal::open_with_model(&conn, EntityModel::parse(M4).unwrap()).unwrap();
        let diff = dal.diff_schema().unwrap();

        assert_eq!(diff.column_changes.len(), 2, "{diff:?}");
        // 统一列表与兼容视图一一对应
        assert_eq!(diff.length_mismatches.len(), 1, "{diff:?}");
        assert_eq!(diff.type_mismatches.len(), 1, "{diff:?}");
        assert_eq!(
            diff.length_mismatches.len()
                + diff.type_mismatches.len()
                + diff.precision_mismatches.len(),
            diff.column_changes.len(),
            "统一列表与三个兼容视图必须同源：{diff:?}"
        );

        let code = diff
            .column_changes
            .iter()
            .find(|c| c.column == "Code")
            .expect("Code 应有长度放宽");
        assert_eq!(code.kind, ColumnChangeKind::Length);
        assert!(code.widening);
        assert!(code.label().contains("长度 20 → 50"), "{}", code.label());

        let flag = diff
            .column_changes
            .iter()
            .find(|c| c.column == "Flag")
            .expect("Flag 应有类型差异");
        assert_eq!(flag.kind, ColumnChangeKind::Type);
        assert!(!flag.widening, "类型变更不属放宽");

        // SQLite 不支持 `ALTER COLUMN`：两类差异都**不生成可执行 DDL**（改由 notes 提示人工），
        // 与归并前的行为一致；可执行 DDL 的方言由 `alter_column_sql_keep_preserves_nullability` 覆盖。
        assert!(diff.alter_sql.is_empty(), "{diff:?}");
        assert!(diff.full_sql.is_empty(), "{diff:?}");

        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 自动改列必须**保留库端可空性/自增**：MySQL 的 `MODIFY COLUMN` 不写 `NULL/NOT NULL`
    /// 会把 `NOT NULL` 悄悄变成可空（历史实现的老问题），这里用 SQL 文本把口径固化。
    #[test]
    fn alter_column_sql_keep_preserves_nullability() {
        const M: &str = r#"<EntityModel><Tables><Table Name="T" TableName="DH_T">
          <Columns>
            <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" Nullable="False" />
            <Column Name="LogTime" DataType="DateTime" Scale="3" Nullable="False" />
          </Columns>
        </Table></Tables></EntityModel>"#;
        let model = EntityModel::parse(M).unwrap();
        let table = model.table("T").unwrap();
        let col = table.column("LogTime").unwrap();

        // MySQL：库端 NOT NULL + 自增 → 两条子句都要保留
        assert_eq!(
            DatabaseKind::MySql.alter_column_sql_keep(table, col, Some(false), true),
            Some(
                "Alter Table `DH_T` Modify Column `LogTime` datetime(3) NOT NULL AUTO_INCREMENT"
                    .into()
            )
        );
        // MySQL：库端可空 → 写 NULL（而不是省略）
        assert_eq!(
            DatabaseKind::MySql.alter_column_sql_keep(table, col, Some(true), false),
            Some("Alter Table `DH_T` Modify Column `LogTime` datetime(3) NULL".into())
        );
        // 旧接口行为不变（MySQL 不写可空性）
        assert_eq!(
            DatabaseKind::MySql.alter_column_sql(table, col),
            Some("Alter Table `DH_T` Modify Column `LogTime` datetime(3)".into())
        );
        // PG 改类型本身不动可空性，不追加子句
        assert_eq!(
            DatabaseKind::PostgreSql.alter_column_sql_keep(table, col, Some(false), false),
            Some("ALTER TABLE \"DH_T\" ALTER COLUMN \"LogTime\" TYPE timestamp(3)".into())
        );
        // SQLite：不支持直接改列 → None（由调用方提示人工处理）
        assert_eq!(
            DatabaseKind::Sqlite.alter_column_sql_keep(table, col, Some(false), false),
            None
        );
    }

    #[test]
    fn migration_off_skips_and_readonly_collects() {
        let dir = temp_dir("migration-off");
        let db = dir.join("test.db");

        // Off：完全跳过——新库不会建表（对齐 C# `SetTables`：mode == Off 直接返回）
        let conn = format!("Data Source={};Provider=SQLite;Migration=Off", db.display());
        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();
        assert_eq!(dal.migration(), Migration::Off);
        let report = dal.sync_schema().unwrap();
        assert!(report.is_empty());
        assert_eq!(report.mode, Migration::Off);
        let mut session = dal.open_session().unwrap();
        assert!(!session.table_exists("DH_Order").unwrap(), "Off 档不应建表");
        drop(session);
        dal.clear_pool();
        drop(dal);

        // ReadOnly：只收集待执行 DDL，不执行（对齐 C# `DDL模式[ReadOnly]，请手工创建表`）
        let conn = format!(
            "Data Source={};Provider=SQLite;Migration=ReadOnly",
            db.display()
        );
        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();
        assert_eq!(dal.migration(), Migration::ReadOnly);
        let report = dal.sync_schema().unwrap();
        assert_eq!(
            report.created_tables,
            vec!["DH_Order"],
            "只读档应报告“将新建”"
        );
        assert!(
            report
                .pending_sql
                .iter()
                .any(|s| s.starts_with("CREATE TABLE")),
            "只读档应收集待执行 DDL：{report:?}"
        );
        let mut session = dal.open_session().unwrap();
        assert!(
            !session.table_exists("DH_Order").unwrap(),
            "只读档不应执行 DDL"
        );
        drop(session);
        dal.clear_pool();
        drop(dal);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_option_and_table_level_migration() {
        let dir = temp_dir("migration-levels");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());

        // 模型级 Migration 作为缺省（对应 XCodeSetting.Migration）
        let mut model = EntityModel::parse(MODEL).unwrap();
        model
            .options
            .raw
            .insert("Migration".into(), "ReadOnly".into());
        let dal = Dal::open_with_model(&conn, model).unwrap();
        assert_eq!(dal.migration(), Migration::ReadOnly, "模型级档位应生效");
        drop(dal);

        // 连接串显式指定优先于模型级（对应 DbBase 从连接串解析 Migration）
        let conn2 = format!("Data Source={};Provider=SQLite;Migration=Off", db.display());
        let mut model = EntityModel::parse(MODEL).unwrap();
        model
            .options
            .raw
            .insert("Migration".into(), "ReadOnly".into());
        let dal = Dal::open_with_model(&conn2, model).unwrap();
        assert_eq!(dal.migration(), Migration::Off, "连接串优先于模型级");

        // 表级只能收紧、不能放大：全局 Off + 表级 Full → 实际 Off
        let xml = r#"<EntityModel><Tables><Table Name="Order" TableName="DH_Order" Migration="Full">
          <Columns><Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" /></Columns>
        </Table></Tables></EntityModel>"#;
        let model = EntityModel::parse(xml).unwrap();
        assert_eq!(model.tables[0].migration, Some(Migration::Full));
        assert_eq!(
            dal.migration().tighten(model.tables[0].migration),
            Migration::Off,
            "表级只能收紧"
        );

        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn table_level_off_blocks_schema_sync() {
        let dir = temp_dir("migration-table");
        let db = dir.join("test.db");
        // 全局 Full + 表级 Off：该表完全跳过
        let xml = r#"<EntityModel><Tables><Table Name="Order" TableName="DH_Order" Migration="Off">
          <Columns><Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" /></Columns>
        </Table></Tables></EntityModel>"#;
        let conn = format!(
            "Data Source={};Provider=SQLite;Migration=Full",
            db.display()
        );
        let dal = Dal::open_with_model(&conn, EntityModel::parse(xml).unwrap()).unwrap();
        let report = dal.sync_schema().unwrap();
        assert!(report.is_empty(), "表级 Off 不应做任何变更：{report:?}");
        let mut session = dal.open_session().unwrap();
        assert!(
            !session.table_exists("DH_Order").unwrap(),
            "表级 Off 不应建表"
        );
        drop(session);
        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_drops_extra_column_and_index_but_keeps_other_tables() {
        let dir = temp_dir("migration-full");
        let db = dir.join("test.db");
        let plain = format!("Data Source={};Provider=SQLite", db.display());

        // 先 On 档建库
        let setup = Dal::open_with_model(&plain, EntityModel::parse(MODEL).unwrap()).unwrap();
        setup.sync_schema().unwrap();
        setup.clear_pool();
        drop(setup);

        // 手工制造“多余物”：多余列 Extra、多余索引 ix_extra、模型外表 DH_Other
        let raw = Dal::open(&plain).unwrap();
        let mut session = raw.open_session().unwrap();
        session
            .execute("ALTER TABLE \"DH_Order\" ADD COLUMN \"Extra\" text", &[])
            .unwrap();
        session
            .execute(
                "CREATE INDEX \"ix_extra\" ON \"DH_Order\" (\"Status\")",
                &[],
            )
            .unwrap();
        session
            .execute("CREATE TABLE \"DH_Other\" (\"X\" int)", &[])
            .unwrap();
        drop(session);
        raw.clear_pool();
        drop(raw);

        // Full 档同步：删多余列与索引；模型外表保留（对齐 XCode：从不触碰模型未声明的表）
        let conn = format!(
            "Data Source={};Provider=SQLite;Migration=Full",
            db.display()
        );
        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();
        let report = dal.sync_schema().unwrap();
        assert_eq!(report.mode, Migration::Full);
        assert_eq!(
            report.dropped_columns,
            vec![("DH_Order".to_string(), "Extra".to_string())],
            "{report:?}"
        );
        assert!(
            report
                .dropped_indexes
                .contains(&("DH_Order".to_string(), "ix_extra".to_string())),
            "{report:?}"
        );
        assert_eq!(report.dropped_indexes.len(), 1, "{report:?}");
        assert!(report.notes.is_empty(), "{report:?}");

        // 库中确认
        let mut session = dal.open_session().unwrap();
        let cols = session.table_columns("DH_Order").unwrap();
        assert!(!cols.iter().any(|c| c.eq_ignore_ascii_case("Extra")));
        assert!(
            session.table_exists("DH_Other").unwrap(),
            "模型外的表从不自动删除"
        );
        drop(session);

        // 再次同步无变更
        assert!(dal.sync_schema().unwrap().is_empty());

        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_reports_unsupported_column_type_change() {
        const TT: &str = r#"<EntityModel><Tables><Table Name="T2" TableName="DH_T2">
          <Columns>
            <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
            <Column Name="Code" DataType="String" Length="50" />
          </Columns>
        </Table></Tables></EntityModel>"#;

        let dir = temp_dir("migration-full-type");
        let db = dir.join("test.db");
        let plain = format!("Data Source={};Provider=SQLite", db.display());

        // 手工建一张与模型类型不符的表（Code 为 int，模型为 nvarchar(50)）
        let setup = Dal::open(&plain).unwrap();
        let mut session = setup.open_session().unwrap();
        session
            .execute(
                "CREATE TABLE \"DH_T2\" (\"Id\" integer PRIMARY KEY AUTOINCREMENT, \"Code\" int)",
                &[],
            )
            .unwrap();
        drop(session);
        setup.clear_pool();
        drop(setup);

        // Full 档：SQLite 不支持直接改列类型 → 记入 notes 并继续，不中断
        let conn = format!(
            "Data Source={};Provider=SQLite;Migration=Full",
            db.display()
        );
        let dal = Dal::open_with_model(&conn, EntityModel::parse(TT).unwrap()).unwrap();
        let report = dal.sync_schema().unwrap();
        assert!(report.altered_columns.is_empty());
        assert!(
            report.notes.iter().any(|n| n.contains("不支持直接改列")
                && n.contains("nvarchar(50)")
                && n.contains("DH_T2.Code")),
            "{report:?}"
        );

        dal.clear_pool();
        drop(dal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn table_crud_roundtrip() {
        let dir = temp_dir("crud");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());

        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();
        dal.sync_schema().unwrap();
        let table = dal.table("Order").unwrap();
        let mut session = dal.open_session().unwrap();

        // 插入
        let id = table
            .insert(
                session.as_mut(),
                &[
                    ("Code", "HLT-001".into()),
                    ("Status", 1.into()),
                    (
                        "CreateTime",
                        chrono::NaiveDate::from_ymd_opt(2026, 9, 26)
                            .unwrap()
                            .and_hms_opt(18, 0, 0)
                            .unwrap()
                            .into(),
                    ),
                ],
            )
            .unwrap();
        assert!(id > 0, "应返回自增主键");

        // 查询
        let row = table
            .find_by_pk(session.as_mut(), &[id.into()])
            .unwrap()
            .unwrap();
        assert_eq!(row.get_by_name("Code").unwrap().as_str(), Some("HLT-001"));
        assert!(table.exists_by_pk(session.as_mut(), &[id.into()]).unwrap());

        // 更新
        let affected = table
            .update_by_pk(session.as_mut(), &[("Status", 9.into())], &[id.into()])
            .unwrap();
        assert_eq!(affected, 1);
        let row = table
            .find_by_pk(session.as_mut(), &[id.into()])
            .unwrap()
            .unwrap();
        assert_eq!(row.get_by_name("Status").unwrap().as_i64(), Some(9));

        // 统计与条件查询
        assert_eq!(table.count(session.as_mut(), None).unwrap(), 1);
        let filter = Where::new().eq("Status", 9);
        assert_eq!(table.count(session.as_mut(), Some(&filter)).unwrap(), 1);

        // 删除
        assert_eq!(
            table.delete_by_pk(session.as_mut(), &[id.into()]).unwrap(),
            1
        );
        assert_eq!(table.count(session.as_mut(), None).unwrap(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn table_save_modes_roundtrip() {
        let dir = temp_dir("save");
        let db = dir.join("test.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());

        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();
        dal.sync_schema().unwrap();
        let table = dal.table("Order").unwrap();
        let mut session = dal.open_session().unwrap();

        use crate::data_access::SaveModes;

        let created = chrono::NaiveDate::from_ymd_opt(2026, 9, 26)
            .unwrap()
            .and_hms_opt(18, 0, 0)
            .unwrap();

        // 先插入一行
        let id = table
            .insert(
                session.as_mut(),
                &[
                    ("Code", "S-001".into()),
                    ("Status", 1.into()),
                    ("CreateTime", created.into()),
                ],
            )
            .unwrap();
        let pk = [DbValue::Int(id)];

        // Upsert：存在则更新
        let affected = table
            .save(
                session.as_mut(),
                &[
                    ("Id", id.into()),
                    ("Code", "S-001".into()),
                    ("Status", 2.into()),
                    ("CreateTime", created.into()),
                ],
                SaveModes::Upsert,
            )
            .unwrap();
        assert_eq!(affected, 1);
        let row = table.find_by_pk(session.as_mut(), &pk).unwrap().unwrap();
        assert_eq!(row.get_by_name("Status").unwrap().as_i64(), Some(2));

        // InsertIgnore：存在则忽略
        let affected = table
            .save(
                session.as_mut(),
                &[
                    ("Id", id.into()),
                    ("Code", "S-001".into()),
                    ("Status", 9.into()),
                    ("CreateTime", created.into()),
                ],
                SaveModes::InsertIgnore,
            )
            .unwrap();
        assert_eq!(affected, 0);
        let row = table.find_by_pk(session.as_mut(), &pk).unwrap().unwrap();
        assert_eq!(row.get_by_name("Status").unwrap().as_i64(), Some(2));

        // Replace：删除后插入
        let affected = table
            .save(
                session.as_mut(),
                &[
                    ("Id", id.into()),
                    ("Code", "S-001".into()),
                    ("Status", 7.into()),
                    ("CreateTime", created.into()),
                ],
                SaveModes::Replace,
            )
            .unwrap();
        assert_eq!(affected, 1);
        let row = table.find_by_pk(session.as_mut(), &pk).unwrap().unwrap();
        assert_eq!(row.get_by_name("Status").unwrap().as_i64(), Some(7));

        // Upsert 主键不存在：插入
        let affected = table
            .save(
                session.as_mut(),
                &[
                    ("Id", 999.into()),
                    ("Code", "S-999".into()),
                    ("Status", 3.into()),
                    ("CreateTime", created.into()),
                ],
                SaveModes::Upsert,
            )
            .unwrap();
        assert_eq!(affected, 1);
        assert!(table.exists_by_pk(session.as_mut(), &[999.into()]).unwrap());

        // 缺少主键列时报错
        assert!(
            table
                .save(session.as_mut(), &[("Code", "X".into())], SaveModes::Upsert)
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
