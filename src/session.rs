//! SQL 会话抽象：对应 DH.NCode 的 `IDbSession`。
//!
//! 上层 ORM（建表迁移、增删改查）只依赖本 trait，具体数据库由各驱动实现：
//! - 已实现：SQLite（[`crate::sqlite::SqliteSession`]）、MySQL（[`crate::mysql::MysqlSession`]）、
//!   SQL Server（[`crate::mssql::MssqlSession`]）、PostgreSQL 系（[`crate::postgres::PostgresSession`]，
//!   含 HighGo/KingBase/VastBase）、Oracle（[`crate::oracle::OracleSession`]）

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::dialect::DatabaseKind;
use crate::error::{Error, Result};
use crate::value::DbValue;

/// 查询结果集：列名 + 数据行。
#[derive(Debug, Clone, Default)]
pub struct RowSet {
    /// 列名（按查询顺序）
    pub columns: Arc<Vec<String>>,
    /// 数据行
    pub rows: Vec<DbRow>,
    /// 列名索引（同一结果集的所有行共享一份；**惰性构建**——只数行不取值的场景零成本）
    pub(crate) index: Arc<OnceLock<Arc<HashMap<String, usize>>>>,
}

impl RowSet {
    /// 按列下标投影：只保留 `indices` 指定的列（顺序与下标一致，越界自动忽略）。
    ///
    /// 供「字段级安全策略」类场景在返回前裁剪列——列名与每行的值同步裁剪，
    /// 不改变行数与行序。
    pub fn project(&self, indices: &[usize]) -> RowSet {
        let columns: Vec<String> = indices
            .iter()
            .filter_map(|i| self.columns.get(*i).cloned())
            .collect();
        let shared = Arc::new(columns.clone());
        let rows: Vec<DbRow> = self
            .rows
            .iter()
            .map(|row| DbRow {
                columns: Arc::clone(&shared),
                values: indices
                    .iter()
                    .filter_map(|i| row.values.get(*i).cloned())
                    .collect(),
                index: Arc::new(OnceLock::new()),
            })
            .collect();
        RowSet {
            columns: shared,
            rows,
            index: Arc::new(OnceLock::new()),
        }
    }

    /// 掩码投影：保留全部列，把 `masks` 指定下标的列值替换为 `replacement` 文本。
    ///
    /// 用于「字段可见但值脱敏」的场景（如 `/Db/Query` 的 `mask` 策略）：调用方仍能按列名
    /// 取到该列（不会报"字段不存在"），但拿到的是 `***`，真实数据不出本机。
    /// 下标越界忽略；行数与行序不变。
    pub fn mask_values(&self, masks: &[usize], replacement: &str) -> RowSet {
        if masks.is_empty() {
            return RowSet {
                columns: Arc::clone(&self.columns),
                rows: self.rows.clone(),
                index: Arc::clone(&self.index),
            };
        }
        let rows: Vec<DbRow> = self
            .rows
            .iter()
            .map(|row| {
                let values: Vec<DbValue> = row
                    .values
                    .iter()
                    .enumerate()
                    .map(|(index, value)| {
                        if masks.contains(&index) {
                            DbValue::Text(replacement.to_string())
                        } else {
                            value.clone()
                        }
                    })
                    .collect();
                DbRow::with_shared_index(self.columns.clone(), values, self.index.clone())
            })
            .collect();
        RowSet {
            columns: Arc::clone(&self.columns),
            rows,
            index: Arc::clone(&self.index),
        }
    }

    /// 创建空结果集。
    pub fn new(columns: Vec<String>) -> Self {
        Self {
            columns: Arc::new(columns),
            rows: Vec::new(),
            index: Arc::new(OnceLock::new()),
        }
    }

    /// 由**共享**列名创建空结果集（驱动层复用列名缓存时使用：同构查询不再重建列名列表）。
    pub(crate) fn with_columns(columns: Arc<Vec<String>>) -> Self {
        Self {
            columns,
            rows: Vec::new(),
            index: Arc::new(OnceLock::new()),
        }
    }

    /// 追加一行。
    pub fn push(&mut self, values: Vec<DbValue>) {
        // 宽表：列名索引与本结果集共享，**首次按名取值时才构建**；小表直接线性比较无需索引
        self.rows.push(DbRow::with_shared_index(
            self.columns.clone(),
            values,
            self.index.clone(),
        ));
    }

    /// 行数。
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// 首行（常用于取单条记录）。
    pub fn first(&self) -> Option<&DbRow> {
        self.rows.first()
    }

    /// 按列名取列序号（忽略大小写）。
    pub fn column_index(&self, name: &str) -> Option<usize> {
        if self.columns.len() <= SMALL_COLUMN_COUNT {
            return self
                .columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(name));
        }
        let index = self
            .index
            .get_or_init(|| Arc::new(build_column_index(&self.columns)));
        lookup_column(index, name)
    }
}

impl<'a> IntoIterator for &'a RowSet {
    type Item = &'a DbRow;
    type IntoIter = std::slice::Iter<'a, DbRow>;

    fn into_iter(self) -> Self::IntoIter {
        self.rows.iter()
    }
}

/// 小列表阀值：列数不超过该值时按名取值走线性比较（避免为少列构建 HashMap）。
pub(crate) const SMALL_COLUMN_COUNT: usize = 8;

/// 单行数据。
#[derive(Debug)]
pub struct DbRow {
    /// 列名（与结果集共享）
    columns: Arc<Vec<String>>,
    /// 值（与列一一对应）
    values: Vec<DbValue>,
    /// 列名 → 下标（**与结果集共享**：仅 8 字节指针，首次按名取值时才构建索引）
    index: Arc<OnceLock<Arc<HashMap<String, usize>>>>,
}

/// 构建列名索引（**原文 + ASCII 小写**双键；重复列名保留首个）。
///
/// 双键的收益：调用方绝大多数直接传模型里的原文列名（生成代码即如此），
/// 此时命中原文键 → **零分配**；只有确实用小写/混合大小写时才退化为一次小写化。
fn build_column_index(columns: &[String]) -> HashMap<String, usize> {
    let mut map = HashMap::with_capacity(columns.len() * 2);
    for (position, name) in columns.iter().enumerate() {
        map.entry(name.clone()).or_insert(position);
        let lower = name.to_ascii_lowercase();
        if lower != *name {
            map.entry(lower).or_insert(position);
        }
    }
    map
}

/// 按列名查索引：先原文精确匹配（不分配），未命中再小写化查找。
fn lookup_column(index: &HashMap<String, usize>, name: &str) -> Option<usize> {
    if let Some(position) = index.get(name) {
        return Some(*position);
    }
    // 原文未命中：大小写不同的情况（`HashMap<String, _>` 可直接用 `&str` 查，无需先分配）
    if name.bytes().all(|b| !b.is_ascii_uppercase()) {
        return None;
    }
    index.get(&name.to_ascii_lowercase()).copied()
}

impl Clone for DbRow {
    fn clone(&self) -> Self {
        // 索引是共享的（`Arc`），克隆只加一次引用计数
        Self {
            columns: self.columns.clone(),
            values: self.values.clone(),
            index: self.index.clone(),
        }
    }
}

impl DbRow {
    /// 创建一行（自带独立列名索引）。
    pub fn new(columns: Arc<Vec<String>>, values: Vec<DbValue>) -> Self {
        Self {
            columns,
            values,
            index: Arc::new(OnceLock::new()),
        }
    }

    /// 创建一行并复用共享列名索引（[`RowSet`] 使用）。
    pub(crate) fn with_shared_index(
        columns: Arc<Vec<String>>,
        values: Vec<DbValue>,
        index: Arc<OnceLock<Arc<HashMap<String, usize>>>>,
    ) -> Self {
        Self {
            columns,
            values,
            index,
        }
    }

    /// 列名索引（惰性构建）。
    fn name_index(&self) -> &HashMap<String, usize> {
        self.index
            .get_or_init(|| Arc::new(build_column_index(&self.columns)))
    }

    /// 全部值。
    pub fn values(&self) -> &[DbValue] {
        &self.values
    }

    /// 消耗并取出全部值。
    pub fn into_values(self) -> Vec<DbValue> {
        self.values
    }

    /// 按位置取值。
    pub fn get(&self, index: usize) -> Option<&DbValue> {
        self.values.get(index)
    }

    /// 按列名取值（忽略大小写；宽表列名索引缓存，小表直接线性比较）。
    pub fn get_by_name(&self, name: &str) -> Option<&DbValue> {
        self.values.get(self.position_of(name)?)
    }

    /// 按列名取出**所有权**（取出后该位置变为 `Null`）。
    ///
    /// 实体映射用：已经把数据行拿到手（`Arc` 独占）时，移动文本/二进制值比再复制一份便宜得多
    /// （每列省一次分配 + 复制）。列名规则与 [`DbRow::get_by_name`] 完全一致。
    pub fn take_by_name(&mut self, name: &str) -> Option<DbValue> {
        let position = self.position_of(name)?;
        Some(std::mem::replace(
            self.values.get_mut(position)?,
            DbValue::Null,
        ))
    }

    /// 列名 → 下标（小表线性比较，宽表走共享列名索引）。
    fn position_of(&self, name: &str) -> Option<usize> {
        if self.columns.len() <= SMALL_COLUMN_COUNT {
            return self
                .columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(name));
        }
        lookup_column(self.name_index(), name)
    }

    /// 组装为 `(列名, 值)` 列表，便于转换为业务结构。
    pub fn entries(&self) -> Vec<(&str, &DbValue)> {
        self.columns
            .iter()
            .map(String::as_str)
            .zip(self.values.iter())
            .collect()
    }

    // ————— 便捷取值（各应用最常写的三行；避免每处再抄一份）—————

    /// 读文本列：**仅 `Text`**，其它类型（含 `DateTime`）返回空串。
    ///
    /// 时间列请用 [`DbRow::time_text`]——`DbValue::as_str()` 只认 `Text`，
    /// 对 `DateTime` 一律返回 `None`，直接用会得到「时间列为空」这种静默错误。
    pub fn text(&self, name: &str) -> String {
        self.get_by_name(name)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    }

    /// 读时间列 → `YYYY-MM-DD HH:MM:SS`（空值/零值返回空串，不显示 1970-01-01）。
    ///
    /// 兼容三种存储形态：`DateTime`（模型 `DataType="DateTime"` 的标准形态）、
    /// 文本日期（旧库/手工导入）、Unix 秒（如 `logs.Time`）。
    /// 统一到**秒**精度，便于直接做「早于/晚于」字符串比较（邀请过期判断等）。
    pub fn time_text(&self, name: &str) -> String {
        let Some(value) = self.get_by_name(name) else {
            return String::new();
        };
        if let Some(dt) = value.as_datetime() {
            if dt.and_utc().timestamp() <= 0 {
                return String::new();
            }
            return dhrust::times::format_datetime_with_digits(&dt, 0);
        }
        if let DbValue::Int(secs) = value {
            if *secs <= 0 {
                return String::new();
            }
            return dhrust::times::from_unix_timestamp(*secs)
                .map(|dt| dhrust::times::format_datetime_with_digits(&dt, 0))
                .unwrap_or_default();
        }
        String::new()
    }

    /// 读整数列（类型不符/缺列返回 0）。
    pub fn i64(&self, name: &str) -> i64 {
        self.get_by_name(name).and_then(|v| v.as_i64()).unwrap_or(0)
    }

    /// 读布尔列：**只有明确写入真值才算 `true`**；`NULL` / 缺列 / 空串 / 脏值一律 `false`。
    ///
    /// 各库布尔列的存储形态不同（SQLite `INTEGER 0/1`、MySQL `TINYINT(1)` / `BIT(1)`、
    /// SQL Server `BIT`、PostgreSQL `BOOLEAN`），驱动分别给出 `Int` / `Bool` / 文本；
    /// [`DbValue::as_bool`] 已统一识别（`0`/`1`、`true`/`false`/`yes`/`no`，大小写与空白不敏感）。
    /// 这里只补「取不到值就按 `false`」这一层，免得每个项目各抄一遍
    /// `get_by_name("X").and_then(|v| v.as_bool()).unwrap_or(false)`。
    ///
    /// **注意**：模型的 `DefaultValue`（如 `AllowPro` 的 `True`）是「新建实体时的属性默认值」，
    /// 不是读库兜底 —— 库里存的是 `NULL` 时就该按 `false` 算，要区分这两种情况请用
    /// [`DbRow::boolean_opt`]。
    pub fn boolean(&self, name: &str) -> bool {
        self.boolean_opt(name).unwrap_or(false)
    }

    /// 读布尔列，**保留「没有值」这一态**（`None` = `NULL` / 缺列 / 空串 / 无法解析）。
    ///
    /// 用于需要区分「库里明确写了 `false`」与「库里根本没值」的场景
    /// （面板把后者显示成「未设置」比显示成「仅 Flash」更便于运维定位）。
    pub fn boolean_opt(&self, name: &str) -> Option<bool> {
        self.get_by_name(name)?.as_bool()
    }

    /// 读 `Int32` 列（Null / 缺列 / 类型不符 → `0`）。
    ///
    /// 与 [`DbRow::i64`] 只差宽度：模型里 `DataType="Int32"` 的列用这个，
    /// 免得每个项目各写一遍 `get_by_name(..).and_then(|v| v.as_i32()).unwrap_or(0)`。
    pub fn i32(&self, name: &str) -> i32 {
        self.get_by_name(name).and_then(|v| v.as_i32()).unwrap_or(0)
    }

    /// 读浮点列（Null / 缺列 / 类型不符 → `0.0`）。
    pub fn f64(&self, name: &str) -> f64 {
        self.get_by_name(name).and_then(|v| v.as_f64()).unwrap_or(0.0)
    }

    /// 读时间列为 `NaiveDateTime`（Null / 缺列 / 无法解析 → `None`）。
    pub fn datetime(&self, name: &str) -> Option<chrono::NaiveDateTime> {
        self.get_by_name(name).and_then(|v| v.as_datetime())
    }

    /// 读**任意类型**列 → 文本（`DbValue::to_text()`：数字/布尔/时间都会转成字符串；Null / 缺列 → 空串）。
    ///
    /// 与 [`DbRow::text`]（只认 `Text`，对数字/时间列返回空串）的区别：
    /// 需要「什么列都按字符串展示」的调用方用这个（各业务项目此前各写一份 `v.to_text()`）。
    pub fn text_any(&self, name: &str) -> String {
        self.get_by_name(name)
            .map(|v| v.to_text())
            .unwrap_or_default()
    }
}

/// 数据库会话：执行 SQL、管理事务。
///
/// 约束 `Send`：会话本身是独占使用的（`&mut self`），但连接池需要把空闲会话
/// 保存在池中供任意线程领取，因此要求会话类型可在线程间移动（不要求 `Sync`）。
pub trait SqlSession: Send {
    /// 数据库类型。
    fn kind(&self) -> DatabaseKind;

    /// 连接存活校验（默认无操作，视为存活）。
    ///
    /// 连接池在**空闲较久后借出前**调用（`PoolOptions::validate_after_idle`），
    /// 失败就丢弃会话重建（不把错误抛给调用方）。MySQL 覆写为协议层 `COM_PING`
    /// （一次往返，不消耗预处理语句配额）。
    fn ping(&mut self) -> Result<()> {
        Ok(())
    }

    /// 执行语句（INSERT/UPDATE/DELETE/DDL），返回受影响行数。
    fn execute(&mut self, sql: &str, params: &[DbValue]) -> Result<u64>;

    /// 执行查询。
    fn query(&mut self, sql: &str, params: &[DbValue]) -> Result<RowSet>;

    /// 执行语句（**参数所有权移交**：驱动可零复制地取走文本/二进制缓冲）。
    ///
    /// 默认实现转调 [`SqlSession::execute`]（借用），语义完全一致；
    /// MySQL 这类「参数值必须 owned」的驱动覆写本方法后，
    /// `DbValue::Text(String)` → `Value::Bytes(Vec<u8>)` 是**所有权移动**（`String::into_bytes`），
    /// 每次执行每列省一次复制 + 分配。
    ///
    /// 调用方在参数**用完后即弃**时（ORM 写路径都是）应优先用它。
    fn execute_owned(&mut self, sql: &str, params: Vec<DbValue>) -> Result<u64> {
        self.execute(sql, &params)
    }

    /// 执行查询（参数所有权移交；语义同 [`SqlSession::execute_owned`]）。
    fn query_owned(&mut self, sql: &str, params: Vec<DbValue>) -> Result<RowSet> {
        self.query(sql, &params)
    }

    /// 当前会话是否处在显式事务中（默认 `false`）。
    ///
    /// 用途：多连接并行批量写只在「不在事务里」时启用（多连接无法保持单事务语义）。
    fn in_transaction(&self) -> bool {
        false
    }

    /// **该批值能否走原生批量插入**（可选优化；默认 `false` = 走 SQL 文本）。
    ///
    /// `rows` 已按 `columns` 对齐（每行长度 = `columns.len()`）。返回 `true` 时调用方
    /// 改调 [`SqlSession::insert_rows_native`]；返回 `false` 时仍走原来的多行
    /// `INSERT … VALUES` 文本路径（行为完全不变）。
    ///
    /// 现实用例：SurrealDB 的 WS `insert` RPC（JSON 对象数组，跳过 SurrealQL 文本解析）
    /// 实测写入吞吐是 `INSERT … VALUES` 文本的 **4.4 倍**（见 `surreal.rs` 注释）。
    fn can_insert_rows_native(&self, columns: &[&str], rows: &[Vec<DbValue>]) -> bool {
        let _ = (columns, rows);
        false
    }

    /// 原生批量插入（仅在 [`SqlSession::can_insert_rows_native`] 为真时调用）；返回写入行数。
    ///
    /// 默认实现报 [`Error::Unsupported`]（未覆写却声明「能走原生」属驱动缺陷）。
    fn insert_rows_native(
        &mut self,
        table: &str,
        columns: &[&str],
        rows: &[Vec<DbValue>],
    ) -> Result<u64> {
        let _ = (table, columns, rows);
        Err(Error::Unsupported(
            "该驱动未实现原生批量插入".to_string(),
        ))
    }

    /// 执行 **DDL**（建表/改表/建索引/删索引等），返回受影响行数。
    ///
    /// 默认实现转调 [`SqlSession::execute`]（无参数）；需要区分协议层的驱动自行覆写：
    /// MySQL 的 prepared 语句在同一会话里读过 `information_schema` 后，再执行
    /// `CREATE INDEX … ((表达式))` 会误报 `ERROR 3107`（2026-11-08 在 8.0.28 上实测），
    /// 因此它改走文本协议。
    fn execute_ddl(&mut self, sql: &str) -> Result<u64> {
        self.execute(sql, &[])
    }

    /// 开启事务。
    fn begin(&mut self) -> Result<()>;
    /// 提交事务。
    fn commit(&mut self) -> Result<()>;

    /// 回滚事务。
    fn rollback(&mut self) -> Result<()>;

    /// 最近一次自增主键值（对应 XCode 插入后的 Identity 回写）。
    fn last_identity(&mut self) -> Result<i64>;

    /// 最近一次自增主键值（带表名）。
    ///
    /// Oracle 需要由表名推导序列（`SEQ_{表名}` 的 CURRVAL），其余数据库忽略 `table` 参数。
    fn last_identity_of(&mut self, table: &str) -> Result<i64> {
        let _ = table;
        self.last_identity()
    }

    /// 插入并返回自增主键（组合操作，对应 C# `DbSession.InsertAndGetIdentity`）。
    ///
    /// 默认实现为 `execute + last_identity_of(table)`；`network` 等需要把
    /// "插入 + 取主键"整体转发给远端的驱动可覆写本方法。
    /// <param name="sql">INSERT 语句</param>
    /// <param name="params">参数</param>
    /// <param name="table">表名（供 Oracle 序列等场景；`None` 表示用会话级自增函数）</param>
    /// <returns>自增主键值</returns>
    fn insert_and_get_identity(
        &mut self,
        sql: &str,
        params: &[DbValue],
        table: Option<&str>,
    ) -> Result<i64> {
        self.execute(sql, params)?;
        match table {
            Some(table) => self.last_identity_of(table),
            None => self.last_identity(),
        }
    }

    /// 插入并返回自增主键（**参数所有权移交**；语义同 [`SqlSession::insert_and_get_identity`]）。
    ///
    /// 默认实现转调借用版；「参数必须 owned」的驱动（MySQL）覆写后插入路径也能零复制。
    fn insert_and_get_identity_owned(
        &mut self,
        sql: &str,
        params: Vec<DbValue>,
        table: Option<&str>,
    ) -> Result<i64> {
        self.insert_and_get_identity(sql, &params, table)
    }

    /// 表是否存在。
    fn table_exists(&mut self, table: &str) -> Result<bool>;

    /// 现有表的列名列表。
    fn table_columns(&mut self, table: &str) -> Result<Vec<String>>;

    /// 表结构目录（驱动内建通道，供反向工程/结构比对）。
    ///
    /// 默认返回 `Ok(None)`：由 [`crate::catalog`] 的通用 SQL 路径处理；
    /// 仅无 SQL 型目录的驱动（如 ODBC 桥的 Access）实现本方法。
    fn catalog_tables(&mut self) -> Result<Option<Vec<crate::catalog::TableInfo>>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDateTime;

    fn row_of(pairs: &[(&str, DbValue)]) -> DbRow {
        let columns: Vec<String> = pairs.iter().map(|(k, _)| (*k).to_string()).collect();
        let values: Vec<DbValue> = pairs.iter().map(|(_, v)| v.clone()).collect();
        DbRow::new(Arc::new(columns), values)
    }

    /// 回归：`DateTime` 列用 `as_str()` 读会静默得到空串——`time_text` 必须取到值
    /// （各应用曾因此在「加入时间/创建时间」上反复出现空白列）。
    #[test]
    fn time_text_reads_datetime_column() {
        let dt = NaiveDateTime::parse_from_str("2026-10-30 19:43:58", "%Y-%m-%d %H:%M:%S").unwrap();
        let row = row_of(&[("JoinedAt", DbValue::DateTime(dt))]);
        assert_eq!(row.time_text("JoinedAt"), "2026-10-30 19:43:58");
        // 旧口径（as_str）在 DateTime 列上确实是空的（用例有效性）
        assert_eq!(row.text("JoinedAt"), "");
    }

    /// 文本日期（旧库/手工导入）也要能读
    #[test]
    fn time_text_reads_text_datetime() {
        let row = row_of(&[("ExpireAt", DbValue::Text("2026-11-06 10:00:00".into()))]);
        assert_eq!(row.time_text("ExpireAt"), "2026-11-06 10:00:00");
    }

    /// Unix 秒（如 logs.Time）也要能读
    #[test]
    fn time_text_reads_unix_seconds() {
        let row = row_of(&[("Time", DbValue::Int(1_800_000_000))]);
        assert_eq!(row.time_text("Time").len(), 19);
    }

    /// 空值/缺列/零值 → 空串（不显示 1970-01-01）
    #[test]
    fn time_text_blank_for_empty() {
        let row = row_of(&[("At", DbValue::Null), ("Zero", DbValue::Int(0))]);
        assert_eq!(row.time_text("At"), "");
        assert_eq!(row.time_text("Zero"), "");
        assert_eq!(row.time_text("Missing"), "");
    }

    /// text / i64：类型不符分别是空串 / 0
    #[test]
    fn text_and_i64_fallbacks() {
        let row = row_of(&[("Name", DbValue::Text("甲".into())), ("Count", DbValue::Int(3))]);
        assert_eq!(row.text("Name"), "甲");
        assert_eq!(row.text("Count"), "");
        assert_eq!(row.i64("Count"), 3);
        assert_eq!(row.i64("Missing"), 0);
    }

    /// 新增的四个便捷取值：i32 / f64 / datetime / text_any
    /// （`text_any` 与 `text` 的口径差异是本组用例的重点：前者 `to_text()` 任何类型都转串）
    #[test]
    fn typed_getters_i32_f64_datetime_and_text_any() {
        let dt = NaiveDateTime::parse_from_str("2026-12-24 08:30:00", "%Y-%m-%d %H:%M:%S").unwrap();
        let row = row_of(&[
            ("Id", DbValue::Int(7)),
            ("Score", DbValue::Float(1.5)),
            ("When", DbValue::DateTime(dt)),
            ("Name", DbValue::Text("甲".into())),
            ("Null", DbValue::Null),
        ]);

        assert_eq!(row.i32("Id"), 7);
        assert_eq!(row.i32("Missing"), 0);
        assert_eq!(row.i32("Null"), 0);

        assert_eq!(row.f64("Score"), 1.5);
        assert_eq!(row.f64("Missing"), 0.0);

        assert_eq!(row.datetime("When"), Some(dt));
        assert_eq!(row.datetime("Null"), None);
        assert_eq!(row.datetime("Missing"), None);

        // text：只认 Text；text_any：数字/时间也转串（对齐各业务仓原先 `v.to_text()` 的口径）
        assert_eq!(row.text("Id"), "");
        assert_eq!(row.text_any("Id"), "7");
        assert_eq!(row.text_any("Name"), "甲");
        assert!(
            row.text_any("When").starts_with("2026-12-24 08:30:00"),
            "text_any 必须把 DateTime 转成时间串：{:?}",
            row.text_any("When")
        );
        assert_eq!(row.text_any("Null"), "");
        assert_eq!(row.text_any("Missing"), "");
    }

    /// boolean：各库布尔形态都要认（SQLite 0/1、MySQL BIT/TINYINT、PostgreSQL true/false）
    #[test]
    fn boolean_reads_common_storage_shapes() {
        let row = row_of(&[
            ("Int1", DbValue::Int(1)),
            ("Int0", DbValue::Int(0)),
            ("BoolTrue", DbValue::Bool(true)),
            ("BoolFalse", DbValue::Bool(false)),
            ("TextTrue", DbValue::Text("true".into())),
            ("TextYes", DbValue::Text(" Yes ".into())),
            ("TextOne", DbValue::Text("1".into())),
            ("TextZero", DbValue::Text("0".into())),
            ("TextFalse", DbValue::Text("FALSE".into())),
        ]);
        assert!(row.boolean("Int1"));
        assert!(!row.boolean("Int0"));
        assert!(row.boolean("BoolTrue"));
        assert!(!row.boolean("BoolFalse"));
        assert!(row.boolean("TextTrue"));
        assert!(row.boolean("TextYes"));
        assert!(row.boolean("TextOne"));
        assert!(!row.boolean("TextZero"));
        assert!(!row.boolean("TextFalse"));
        // 列名大小写不敏感（各家驱动返回的列名大小写不一致）
        assert!(row.boolean("int1"));
    }

    /// boolean：`NULL` / 缺列 / 空串 / 脏值 一律 false（用户 2026-11-11 定：NULL/缺失为 false）
    #[test]
    fn boolean_null_missing_and_dirty_mean_false() {
        let row = row_of(&[("Nil", DbValue::Null), ("Blank", DbValue::Text("  ".into()))]);
        assert!(!row.boolean("Nil"));
        assert!(!row.boolean("Missing"));
        assert!(!row.boolean("Blank"));
        assert!(!row.boolean("Dirty"));
        let dirty = row_of(&[("Dirty", DbValue::Text("abc".into()))]);
        assert!(!dirty.boolean("Dirty"));
    }

    /// boolean_opt：保留「没有值」这一态，供面板区分「写了 false」与「根本没值」
    #[test]
    fn boolean_opt_keeps_unset_state() {
        let row = row_of(&[
            ("Yes", DbValue::Int(1)),
            ("No", DbValue::Int(0)),
            ("Nil", DbValue::Null),
            ("Blank", DbValue::Text(String::new())),
        ]);
        assert_eq!(row.boolean_opt("Yes"), Some(true));
        assert_eq!(row.boolean_opt("No"), Some(false));
        assert_eq!(row.boolean_opt("Nil"), None);
        assert_eq!(row.boolean_opt("Blank"), None);
        assert_eq!(row.boolean_opt("Missing"), None);
    }
}
