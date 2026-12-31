//! 数据模型：`Model.xml`（XCode 数据建模文件）的解析、内存表示与写出。
//!
//! 文件结构与 DH.NCode/XCode 完全一致，可直接沿用 C# 项目中已有的 `Model.xml`：
//!
//! ```xml
//! <EntityModel xmlns="https://newlifex.com/Model202509.xsd">
//!   <Option>
//!     <Namespace>Demo.Entity</Namespace>
//!     <ConnName>DH</ConnName>
//!   </Option>
//!   <Tables>
//!     <Table Name="JiLiYu" TableName="DH_JiLiYu" Description="激励语">
//!       <Columns>
//!         <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" Description="编号" />
//!       </Columns>
//!       <Indexes>
//!         <Index Columns="Code" Unique="True" />
//!       </Indexes>
//!     </Table>
//!   </Tables>
//! </EntityModel>
//! ```
//!
//! 说明：
//! - 解析时按 XML 局部名匹配（忽略命名空间版本差异，兼容 Model202509 等各期 XSD）
//! - 属性语义与 XCode 对齐：`Nullable` 缺省为 `false`（即 NOT NULL）、`TableName` 缺省等于 `Name`
//! - 未知属性/未知元素一律忽略，保证向后兼容

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use roxmltree::{Document, Node};

use crate::error::{Error, Result};
use crate::migration::Migration;
use crate::types::DataType;

/// 默认的模型命名空间（与当前 XCode 版本一致）。
pub const MODEL_NAMESPACE: &str = "https://newlifex.com/Model202509.xsd";

/// MySQL/InnoDB 服务器层单行大小上限（字节；TEXT/BLOB 只计 20 字节指针）。
///
/// utf8mb4 下 `varchar(n)` 按 `4n` 字节计入该预算：`varchar(16000)` ≈ 64000 字节，
/// 叠加同表其它列极容易触发 `ERROR 1118 Row size too large`（实际事故见使用规范 §2.1）。
pub const MYSQL_MAX_ROW_BYTES: usize = 65_535;

/// 规范阈值：`String` 列长度超过它就必须用 `Text`（MySQL→`LONGTEXT`）。
///
/// 取 2000（约 8000 字节）而非方言上限 16383，是为了给同表其它列留出足够行内预算。
pub const MYSQL_SAFE_VARCHAR_CHARS: i32 = 2_000;

/// 实体模型（一个 Model.xml 的完整内容）。
#[derive(Debug, Clone, PartialEq)]
pub struct EntityModel {
    /// 文件版本号（原样保留，写出时回写）
    pub version: Option<String>,
    /// 模型版本号（原样保留）
    pub model_version: Option<String>,
    /// 文档地址（原样保留）
    pub document: Option<String>,
    /// 全局配置
    pub options: ModelOptions,
    /// 数据表
    pub tables: Vec<TableMeta>,
}

/// `<Option>` 全局配置。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelOptions {
    /// 原始键值对（保留全部配置项，键为元素局部名）
    pub raw: BTreeMap<String, String>,
}

impl ModelOptions {
    /// 读取配置项（不存在或为空时返回 None）。
    pub fn get(&self, name: &str) -> Option<&str> {
        match self.raw.get(name) {
            Some(v) if !v.is_empty() => Some(v),
            _ => None,
        }
    }

    /// 命名空间（`Namespace`）。
    pub fn namespace(&self) -> Option<&str> {
        self.get("Namespace")
    }

    /// 数据库连接名（`ConnName`）。
    pub fn conn_name(&self) -> Option<&str> {
        self.get("ConnName")
    }

    /// 输出目录（`Output`）。
    pub fn output(&self) -> Option<&str> {
        self.get("Output")
    }

    /// 实体基类（`BaseClass`）。
    pub fn base_class(&self) -> Option<&str> {
        self.get("BaseClass")
    }

    /// 模型级迁移档位（`Migration`）。
    ///
    /// 对应 DH.NCode 的全局 `XCodeSetting.Migration`（缺省 `On`）；连接串中显式指定
    /// `Migration=...` 时以连接串为准（与 `DbBase` 从连接串解析一致）。
    /// <returns>档位；未配置或无法识别时为 None</returns>
    pub fn migration(&self) -> Option<Migration> {
        self.get("Migration").and_then(Migration::parse)
    }
}

/// 审计列位图（[`TableMeta::audit_flags`] 的位定义）。
pub mod audit_flags {
    /// `CreateTime`（DateTime）
    pub const CREATE_TIME: u16 = 1 << 0;
    /// `UpdateTime`（DateTime）
    pub const UPDATE_TIME: u16 = 1 << 1;
    /// `CreateUser`（String）
    pub const CREATE_USER: u16 = 1 << 2;
    /// `UpdateUser`（String）
    pub const UPDATE_USER: u16 = 1 << 3;
    /// `CreateUserID`（Int32/Int64）
    pub const CREATE_USER_ID: u16 = 1 << 4;
    /// `UpdateUserID`（Int32/Int64）
    pub const UPDATE_USER_ID: u16 = 1 << 5;
    /// `TraceId`（String）
    pub const TRACE_ID: u16 = 1 << 6;
    /// `CreateIP`（String）
    pub const CREATE_IP: u16 = 1 << 7;
    /// `UpdateIP`（String）
    pub const UPDATE_IP: u16 = 1 << 8;
}

/// 单个列对应的审计位（不是审计列返回 `None`）。
///
/// **列名 + 类型**双重判定，规则与拦截器自动填充完全一致；
/// 生成器（必填校验排除）与拦截器（自动写值）共用本函数，避免两处各维护一份名单。
pub fn audit_flag_of(name: &str, data_type: DataType) -> Option<u16> {
    let is_int = matches!(data_type, DataType::Int32 | DataType::Int64);
    let is_string = data_type == DataType::String;
    let is_datetime = data_type == DataType::DateTime;
    if is_datetime && name.eq_ignore_ascii_case("CreateTime") {
        Some(audit_flags::CREATE_TIME)
    } else if is_datetime && name.eq_ignore_ascii_case("UpdateTime") {
        Some(audit_flags::UPDATE_TIME)
    } else if is_string && name.eq_ignore_ascii_case("CreateUser") {
        Some(audit_flags::CREATE_USER)
    } else if is_string && name.eq_ignore_ascii_case("UpdateUser") {
        Some(audit_flags::UPDATE_USER)
    } else if is_int && name.eq_ignore_ascii_case("CreateUserID") {
        Some(audit_flags::CREATE_USER_ID)
    } else if is_int && name.eq_ignore_ascii_case("UpdateUserID") {
        Some(audit_flags::UPDATE_USER_ID)
    } else if is_string && name.eq_ignore_ascii_case("TraceId") {
        Some(audit_flags::TRACE_ID)
    } else if is_string && name.eq_ignore_ascii_case("CreateIP") {
        Some(audit_flags::CREATE_IP)
    } else if is_string && name.eq_ignore_ascii_case("UpdateIP") {
        Some(audit_flags::UPDATE_IP)
    } else {
        None
    }
}

/// 数据表定义（`<Table>`）。
#[derive(Debug, Clone)]
pub struct TableMeta {
    /// 实体名（`Name`，如 `JiLiYu`）
    pub name: String,
    /// 数据库表名（`TableName`，如 `DH_JiLiYu`）
    pub table_name: String,
    /// 说明（`Description`）
    pub description: String,
    /// 表级连接名覆盖（少见）
    pub conn_name: Option<String>,
    /// 树形实体基类（`BaseType`，如 `EntityTree`）。
    ///
    /// 与 C# 一致：仅作为**元数据保真保留**（`EntityTree` 的树形语义：`ParentId`/`Childs`
    /// 与递归操作）目前不做运行时实现，避免无声丢失。
    pub base_type: Option<String>,
    /// 表级迁移档位（对应 DH.NCode 的 `TableItem.Migration`；只能收紧、不能放大，
    /// 空值表示继承全局配置）
    pub migration: Option<Migration>,
    /// 仅插入表（对应 DH.NCode 的 `InsertOnly`：日志表/记录表/事件表）。
    ///
    /// 语义与 C# 一致：
    /// - **禁止修改/删除**（`Entity::update` / `delete` 直接报错）；
    /// - **保存时不查存在性**，直接插入（队列 flush 直接批量 `INSERT`，
    ///   省掉每行的存在性查询——这是该配置带来的真实性能收益）；
    /// - 代码生成不产出更新/删除相关用例（由实体自己声明 [`crate::entity::Entity::insert_only`]）。
    pub insert_only: bool,
    /// 是否为视图（对应 DH.NCode 的 `TableItem.IsView`：`[BindTable(IsView=true)]`
    /// 或表名以 `#` 开头）。
    ///
    /// 视图在 C# 侧的表现（`EntitySession`）：
    /// - 所有增/删/改（含批量）**直接招异常**「视图无法添删改！」；
    /// - 结构迁移（InitData / CheckModel / 建表）**全部跳过**。
    pub is_view: bool,
    /// 实体缓存阀值（`MaxCacheCount`，默认 1000）：表行数小于该值时，生成的
    /// `find_by_xxx` 与 [`crate::entity::Entity::find_cached_by`] **直接走整表实体缓存**。
    ///
    /// 对齐 C# `EntityBuilder`：
    /// - 缺省 1000；`MaxCacheCount="0"` 完全禁用缓存分支；
    /// - **含 `DataScale` 为 `time` / `timeShard` 的列（时序/大表分表）→ 强制 0**（对齐 `Prepare` 里的大表不缓存）。
    pub max_cache_count: i32,
    /// 列定义
    pub columns: Vec<ColumnMeta>,
    /// 索引定义
    pub indexes: Vec<IndexMeta>,
    /// 审计列位图缓存（惰性，首次 [`TableMeta::audit_flags`] 时填充；**不参与相等比较**）
    pub audit_columns: OnceLock<u16>,
    /// 未显式解析的其余属性（键值原样保留，保证解析→写出往返不丢；如 `IgnoreNameCase`）
    pub extra: Vec<(String, String)>,
}

impl PartialEq for TableMeta {
    fn eq(&self, other: &Self) -> bool {
        // `audit_columns` 只是派生缓存，不参与比较（否则同一模型初始化前后会“不相等”）。
        self.name == other.name
            && self.table_name == other.table_name
            && self.description == other.description
            && self.conn_name == other.conn_name
            && self.base_type == other.base_type
            && self.migration == other.migration
            && self.insert_only == other.insert_only
            && self.is_view == other.is_view
            && self.max_cache_count == other.max_cache_count
            && self.columns == other.columns
            && self.indexes == other.indexes
            && self.extra == other.extra
    }
}

impl TableMeta {
    /// 数据库实际表名（`TableName` 为空时退回 `Name`）。
    pub fn effective_table_name(&self) -> &str {
        if self.table_name.is_empty() {
            &self.name
        } else {
            &self.table_name
        }
    }

    /// 整表在 MySQL 行内的估算字节数（varchar 按 `4×长度+2`，Text/BLOB 只计指针）。
    ///
    /// 背景：MySQL 服务器层单行上限 **65535 字节**（不含 TEXT/BLOB 内容），
    /// utf8mb4 下 `varchar(n)` 占 `4n` 字节。曾发生 `varchar(16000)`（≈64000 字节）
    /// 叠加已有列导致 `ERROR 1118 Row size too large`、启动建表/加列失败的事故。
    pub fn mysql_row_bytes(&self) -> usize {
        self.columns.iter().map(|c| c.mysql_row_bytes()).sum()
    }

    /// 超过 MySQL 单行上限时的可读说明（含建议改 `Text` 的列；未超限返回 `None`）。
    pub fn mysql_row_size_issue(&self) -> Option<String> {
        let bytes = self.mysql_row_bytes();
        if bytes <= MYSQL_MAX_ROW_BYTES {
            return None;
        }
        let mut candidates: Vec<String> = self
            .columns
            .iter()
            .filter(|c| c.data_type == DataType::String && c.effective_length() > 0)
            .map(|c| format!("{}({})", c.name, c.effective_length()))
            .collect();
        candidates.sort_by_key(|s| std::cmp::Reverse(s.len()));
        candidates.truncate(5);
        Some(format!(
            "表 {} 按 MySQL utf8mb4 估算行内占用 {} 字节，超过上限 {} 字节（varchar 按 4 字节/字符计）；\
             请把最长文本列改用 DataType=\"Text\"（MySQL→LONGTEXT）：{}",
            self.effective_table_name(),
            bytes,
            MYSQL_MAX_ROW_BYTES,
            candidates.join(", ")
        ))
    }

    /// 按列名查找（忽略大小写；`Name` 或 `ColumnName` 均匹配）。
    pub fn column(&self, name: &str) -> Option<&ColumnMeta> {
        self.columns.iter().find(|c| {
            c.name.eq_ignore_ascii_case(name)
                || c.column_name
                    .as_deref()
                    .is_some_and(|cn| cn.eq_ignore_ascii_case(name))
        })
    }

    /// 审计列位图（`CreateTime` / `UpdateTime` / `*User*` / `TraceId` 是否存在且类型匹配）。
    ///
    /// 拦截器每次写入都要判断「本表有没有这些列」。逐列线性扫描在宽表上是几十次字符串比较、
    /// 而写入是物联网场景的热路径；首次使用时扫描一次并缓存，后续 O(1)。
    /// 模型解析后列不再变化，缓存安全。
    pub fn audit_flags(&self) -> u16 {
        *self.audit_columns.get_or_init(|| {
            let mut flags = 0u16;
            for column in &self.columns {
                if let Some(flag) = audit_flag_of(&column.name, column.data_type) {
                    flags |= flag;
                }
            }
            flags
        })
    }

    /// 主键列（按声明顺序）。
    pub fn primary_keys(&self) -> Vec<&ColumnMeta> {
        self.columns.iter().filter(|c| c.primary_key).collect()
    }

    /// 自增列（若有）。
    pub fn identity(&self) -> Option<&ColumnMeta> {
        self.columns.iter().find(|c| c.identity)
    }

    /// 数据库实际列名（`ColumnName` 为空时退回 `Name`）。
    pub fn effective_column_name<'a>(&self, column: &'a ColumnMeta) -> &'a str {
        match column.column_name.as_deref() {
            Some(v) if !v.is_empty() => v,
            _ => &column.name,
        }
    }

    /// 时间分表规格（`None` = 该表不分表）。
    ///
    /// 来源：某列的 `DataScale="timeShard:表模板[:连接模板]"`（对应 C# `EntityBuilder.BuildShardPolicy`）。
    /// 模板按 C# 规则包装为 `{0}_{1:段}`：
    /// - `timeShard:dd` → 表模板 `{0}_{1:dd}`（按天分表）；
    /// - `timeShard:yyyyMMdd:yyyy` → 表模板 `{0}_{1:yyyyMMdd}` + 连接模板 `{0}_{1:yyyy}`（按天分表 + 按年分库）。
    ///
    /// `field` 取**物理列名**，与 [`crate::dal::TableRef::insert`] 的列名、`Where` 条件的列名一致。
    pub fn shard_spec(&self) -> Option<ShardSpec> {
        let column = self.columns.iter().find(|c| {
            c.data_scale
                .as_deref()
                .is_some_and(|v| v.trim().to_ascii_lowercase().starts_with("timeshard:"))
        })?;
        let raw = column.data_scale.as_deref().unwrap_or("").trim();
        let mut parts = raw.split(':');
        parts.next(); // 前缀 timeShard
        let table_part = parts.next().unwrap_or("").trim();
        let conn_part = parts.next().unwrap_or("").trim();
        if table_part.is_empty() && conn_part.is_empty() {
            return None;
        }
        let wrap = |p: &str| format!("{{0}}_{{1:{p}}}");
        Some(ShardSpec {
            field: self.effective_column_name(column).to_string(),
            table_policy: if table_part.is_empty() {
                String::new()
            } else {
                wrap(table_part)
            },
            conn_policy: if conn_part.is_empty() {
                String::new()
            } else {
                wrap(conn_part)
            },
        })
    }
}

/// 时间分表规格（`DataScale="timeShard:表模板[:连接模板]"` 的解析结果）。
///
/// 只做"描述"，执行由 [`crate::shards::TimeShardPolicy`] 完成（见 `ShardSpec::to_policy`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardSpec {
    /// 分表字段（物理列名）
    pub field: String,
    /// 表名模板（`{0}_{1:...}`；空 = 不按表拆）
    pub table_policy: String,
    /// 连接名模板（`{0}_{1:...}`；空 = 不按库拆）
    pub conn_policy: String,
}

/// 数据列定义（`<Column>`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnMeta {
    /// 属性名（`Name`）
    pub name: String,
    /// 数据库列名（`ColumnName`，缺省与 Name 相同）
    pub column_name: Option<String>,
    /// 数据类型（`DataType`）
    pub data_type: DataType,
    /// 原始类型（`RawType`，反向工程时用于保持目标库字段类型）
    pub raw_type: Option<String>,
    /// 向量元素类型（`VectorType`，仅 `DataType="Vector"` 时生效）
    ///
    /// 取值：`FLOAT32`（缺省）/ `FLOAT16` / `BFLOAT16` / `INT8` / `BINARY`
    /// （wodenbase `VECTOR(n, datatype)`）。**维度用 `Length` 表达**（`Length="768"`）。
    pub vector_type: Option<String>,
    /// 长度（`Length`）。语义（与 C# XCode 一致）：
    /// - `> 0`：显式长度（`varchar(n)`）；
    /// - `0`：**未声明** —— [`ColumnMeta::effective_length`] 会按 XCode 默认补成 `50`；
    /// - `-1`：显式 `DataType="Text"`（不限长，建 `longtext`/`text`/`clob`，MySQL 索引需前缀）。
    ///
    /// 模型解析时 `String` 与 `Text` 都映射为 [`DataType::String`]，必须靠 `-1` 记住「显式 Text」，
    /// 否则默认补 50 会把长文本列缩成 `varchar(50)`（写入超长直接失败）。
    /// 建表 / 索引前缀 / 行大小估算一律用 [`ColumnMeta::effective_length`]，**不要直接读本字段**。
    pub length: i32,
    /// 精度（`Precision`）
    pub precision: i32,
    /// 小数位（`Scale`）
    pub scale: i32,
    /// 是否自增（`Identity`）
    pub identity: bool,
    /// 是否主键（`PrimaryKey`）
    pub primary_key: bool,
    /// 是否主字段（`Master`，代表数据行意义的业务字段）
    pub master: bool,
    /// 是否允许空（`Nullable`，缺省 false 即 NOT NULL）
    pub nullable: bool,
    /// 默认值（`DefaultValue`）
    pub default_value: Option<String>,
    /// 说明（`Description`）
    pub description: String,
    /// 枚举类型（`Type`，如 `Dto.HardwareType`，代码生成时引用）
    pub enum_type: Option<String>,
    /// 数据规模（`DataScale`，大数据分表相关）
    pub data_scale: Option<String>,
    /// 关联映射（`Map`，格式 Role.Id.Name）
    pub map: Option<String>,
    /// 显示选项（`ShowIn`）
    pub show_in: Option<String>,
    /// 模型类开关（`Model`，`"False"` 表示排除；对应 DH.NCode 的 `Properties["Model"]`）
    pub model: Option<String>,
    /// 界面分组（`Category`；C# 模型里大量使用，Rust 侧仅保真保留）
    pub category: Option<String>,
    /// 编辑器/展示类型（`ItemType`，如 `file`/`GMK`/`mail`/`mobile`/`image`/`TimeSpan`；仅保真保留）
    pub item_type: Option<String>,
    /// 是否参与实体缓存（`UsingCache`，C# `Device.Uuid` 标了 `False`；仅保真保留）
    pub using_cache: Option<bool>,
    /// 未显式解析的其余属性（键值原样保留，如 C# 模型里拼写错误的 `Lengt`）
    pub extra: Vec<(String, String)>,
}

impl ColumnMeta {
    /// XCode 语义下的**生效长度**（`String` 专用）：
    /// - `> 0` → 该长度；
    /// - `== 0`（模型没写 Length）→ **50**（XCode 生成实体时 `[DataObjectField(..., 50)]`，建 `varchar(50)`）；
    /// - `< 0`（显式 `DataType="Text"`）→ **0**，表示不限长（建 `longtext`/`text`/`clob`）。
    ///
    /// 建表 / 索引前缀 / 行大小估算都只看这个方法，**不要直接读 `length`**：
    /// 否则「模型没写 Length」会被当成 longtext，与 C# 建的 `varchar(50)` 不一致，
    /// MySQL 上再建索引就必须加 `(191)` 前缀 → 遇上短列直接 `ERROR 1089`。
    pub fn effective_length(&self) -> i32 {
        if self.length > 0 {
            self.length
        } else if self.length < 0 {
            0
        } else {
            50
        }
    }

    /// 该列在 MySQL 行内的估算字节数。
    ///
    /// - `varchar(n)`：`4n + 2`（utf8mb4 + 长度前缀）
    /// - `Text`（显式不限长 String）：20（行内只存指针）
    /// - `Json`：20（MySQL 的 JSON 列行内只存指针，实际内容在溢出页）
    /// - `Binary`：有长度按长度、无长度按 20
    /// - 其它固定宽度类型：按 8 字节粗略计（datetime/decimal 实际更小，留余量）
    pub fn mysql_row_bytes(&self) -> usize {
        match self.data_type {
            DataType::String => {
                let n = self.effective_length();
                if n > 0 { (n as usize) * 4 + 2 } else { 20 }
            }
            DataType::Json => 20,
            // 向量列：行内按溢出指针估算（与 JSON 同口径）
            DataType::Vector => 20,
            DataType::Binary => {
                if self.length > 0 {
                    self.length as usize
                } else {
                    20
                }
            }
            _ => 8,
        }
    }

    /// 是否“超宽 varchar”（规范要求改用 `Text`，避免整行超 MySQL 65535 字节）。
    pub fn is_wide_varchar(&self) -> bool {
        self.data_type == DataType::String && self.effective_length() > MYSQL_SAFE_VARCHAR_CHARS
    }
}

/// 索引方法/类型（`<Index Type="…">`；缺省 [`IndexMethod::BTree`]）。
///
/// `FullText` / `Hnsw` / `Ivf` 是 wodenbase 扩展（MySQL 8 没有 `HNSW`/`IVF`）；
/// MySQL 的 `FULLTEXT` 也走 `FullText`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IndexMethod {
    /// 普通 B-tree / 唯一索引（各库都有；缺省）
    #[default]
    BTree,
    /// 全文索引（`CREATE FULLTEXT INDEX …`；wodenbase / MySQL）
    FullText,
    /// wodenbase 向量索引：`USING HNSW`
    Hnsw,
    /// wodenbase 向量索引：`USING IVF`
    Ivf,
}

impl IndexMethod {
    /// 解析 `Type` 属性（忽略大小写；不认识的返回 `None`）。
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "btree" | "normal" | "index" => Some(IndexMethod::BTree),
            "fulltext" | "full_text" | "full text" => Some(IndexMethod::FullText),
            "hnsw" => Some(IndexMethod::Hnsw),
            "ivf" => Some(IndexMethod::Ivf),
            _ => None,
        }
    }

    /// 模型里的写法（`BTree` / `FullText` / `HNSW` / `IVF`）。
    pub fn name(&self) -> &'static str {
        match self {
            IndexMethod::BTree => "BTree",
            IndexMethod::FullText => "FullText",
            IndexMethod::Hnsw => "HNSW",
            IndexMethod::Ivf => "IVF",
        }
    }

    /// 是否向量索引（HNSW / IVF）。
    pub fn is_vector(&self) -> bool {
        matches!(self, IndexMethod::Hnsw | IndexMethod::Ivf)
    }
}

/// 索引定义（`<Index>`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IndexMeta {
    /// 索引名（缺省由生成器编制；**表达式索引必须显式给出**）
    pub name: Option<String>,
    /// 组成列（按顺序）
    pub columns: Vec<String>,
    /// 是否唯一索引
    pub unique: bool,
    /// 表达式索引（MySQL 8.0.13+ 函数索引 / 8.0.17+ JSON 多值索引等）。
    ///
    /// 与 `columns` 互斥：设置后生成 `CREATE INDEX … ((表达式))`。
    /// 典型用途——JSON 列本身不能直接建索引（`ERROR 3152`），必须走表达式：
    ///
    /// ```xml
    /// <!-- 多值索引：`WHERE 'x' MEMBER OF (Payload->'$.tags')` 可走索引 -->
    /// <Index Name="ix_doc_tags" Expression="CAST(Payload-&gt;'$.tags' AS CHAR(20) ARRAY)" />
    /// <!-- 函数索引：按 JSON 标量排序/等值 -->
    /// <Index Name="ix_doc_count" Expression="CAST(Payload-&gt;'$.count' AS UNSIGNED)" />
    /// ```
    pub expression: Option<String>,
    /// 索引方法（`Type="FullText"` / `"HNSW"` / `"IVF"`；缺省 B-tree）
    pub method: IndexMethod,
    /// 部分索引谓词（`Where="Active = 1"`）：只索引满足谓词的行（wodenbase `CREATE INDEX … WHERE …`）
    pub where_clause: Option<String>,
    /// 向量索引距离度量（`Metric="Cosine"` / `L2` / `Dot` / `Hamming` / `Jaccard`）
    pub metric: Option<String>,
    /// HNSW 图连接数（`M="16"`）
    pub m: Option<i32>,
    /// HNSW 构建搜索宽度（`EfConstruction="200"`）
    pub ef_construction: Option<i32>,
    /// IVF 倒排列表数（`Nlist="128"`）
    pub nlist: Option<i32>,
    /// 向量量化（`Quantization="sq8"` / `sq4` / `pq` / `bq` / `none`）
    pub quantization: Option<String>,
}

impl EntityModel {
    /// 全部表的 MySQL 行大小问题（空 = 通过）；视图不参与。
    pub fn mysql_row_size_issues(&self) -> Vec<String> {
        self.tables
            .iter()
            .filter(|t| !t.is_view)
            .filter_map(|t| t.mysql_row_size_issue())
            .collect()
    }

    /// 从文件路径加载。
    pub fn load(path: &Path) -> Result<Self> {
        let text = dhrust::io::read_all_text(path)?;
        Self::parse(&text)
    }

    /// 从 XML 文本解析。
    pub fn parse(text: &str) -> Result<Self> {
        let doc = Document::parse(text).map_err(|e| Error::Xml(e.to_string()))?;
        let root = doc.root_element();
        if !root.tag_name().name().eq_ignore_ascii_case("EntityModel") {
            return Err(Error::Xml(format!(
                "根元素应为 EntityModel，实际为 {}",
                root.tag_name().name()
            )));
        }

        let mut model = EntityModel {
            version: attr_string(&root, "Version"),
            model_version: attr_string(&root, "ModelVersion"),
            document: attr_string(&root, "Document"),
            options: ModelOptions::default(),
            tables: Vec::new(),
        };

        for child in root.children().filter(Node::is_element) {
            match child.tag_name().name() {
                "Option" => parse_options(&child, &mut model.options),
                "Tables" => {
                    for table_node in child.children().filter(Node::is_element) {
                        if table_node.tag_name().name() == "Table" {
                            model.tables.push(parse_table(&table_node)?);
                        }
                    }
                }
                _ => {}
            }
        }

        Ok(model)
    }

    /// 按实体名查找表（忽略大小写）。
    pub fn table(&self, name: &str) -> Option<&TableMeta> {
        self.tables.iter().find(|t| {
            t.name.eq_ignore_ascii_case(name) || t.effective_table_name().eq_ignore_ascii_case(name)
        })
    }

    /// 模型级连接名（`<Option><ConnName>`，缺省/空白返回 `None`）。
    pub fn model_conn(&self) -> Option<&str> {
        self.options
            .conn_name()
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }

    /// 某张表**实际归属**的连接名：表级 `ConnName` 优先，否则取模型级 `ConnName`。
    ///
    /// 这就是 C# `DH.NCode` 的「`TableItem.ConnName` 缺省用 `EntityModel.ConnName`」，
    /// 建表/迁移（[`crate::Dal::sync_schema_for`]）与面板「表在哪个库」都必须是**同一条规则**，
    /// 所以只在这里实现一次，消费方不要再各写一份。
    ///
    /// 两级都没配时返回 `None`（= 由调用方用自己的默认连接），与「模型级 `ConnName` 未配置」的历史行为一致。
    pub fn table_conn<'a>(&'a self, table: &'a TableMeta) -> Option<&'a str> {
        table
            .conn_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .or_else(|| self.model_conn())
    }

    /// 表是否归属指定连接（`conn` 忽略大小写）。
    ///
    /// 「两级都没配」的表视为**归属当前连接**（`conn` 传什么就属于什么）——
    /// 与 [`crate::Databases::store`] 里「模型级连接没配置时由本连接代管」的判定保持一致。
    pub fn table_belongs_to_conn(&self, table: &TableMeta, conn: &str) -> bool {
        match self.table_conn(table) {
            Some(name) => name.eq_ignore_ascii_case(conn.trim()),
            None => true,
        }
    }

    /// 归属指定连接的全部表（表级 `ConnName` 优先，否则模型级；两级都没配的视为归属本连接）。
    ///
    /// 面板「按连接看表 / 按物理表名反查实体」、迁移「只处理本库的表」都用它，
    /// 判定口径与建表（[`crate::Dal::sync_schema_for`]）完全一致。
    pub fn tables_of_conn(&self, conn: &str) -> Vec<&TableMeta> {
        self.tables
            .iter()
            .filter(|table| self.table_belongs_to_conn(table, conn))
            .collect()
    }

    /// 仅包含指定表的新模型（用于切片生成/局部迁移）。
    pub fn subset(&self, tables: &[&str]) -> EntityModel {
        let mut cloned = self.clone();
        cloned.tables.retain(|t| {
            tables.iter().any(|n| {
                t.name.eq_ignore_ascii_case(n) || t.effective_table_name().eq_ignore_ascii_case(n)
            })
        });
        cloned
    }

    /// 序列化为 Model.xml 文本（与 C# 版可互读）。
    pub fn to_xml(&self) -> String {
        let mut out = String::with_capacity(4096);
        out.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
        out.push_str(&format!("<EntityModel xmlns=\"{MODEL_NAMESPACE}\""));
        write_attr(&mut out, "Version", self.version.as_deref());
        write_attr(&mut out, "ModelVersion", self.model_version.as_deref());
        write_attr(&mut out, "Document", self.document.as_deref());
        out.push_str(">\n");

        // Option
        out.push_str("  <Option>\n");
        for (key, value) in &self.options.raw {
            out.push_str(&format!("    <{key}>{}</{key}>\n", escape_text(value)));
        }
        out.push_str("  </Option>\n");

        // Tables
        out.push_str("  <Tables>\n");
        for table in &self.tables {
            out.push_str(&format!(
                "    <Table{} Description=\"{}\">\n",
                write_name_and_table_name(table),
                escape_attr(&table.description)
            ));

            out.push_str("      <Columns>\n");
            for col in &table.columns {
                out.push_str("        <Column");
                write_attr(&mut out, "Name", Some(&col.name));
                write_attr(&mut out, "ColumnName", col.column_name.as_deref());
                // `length = -1` 是显式 Text 的标记：反写时要还原成 `DataType="Text"`，
                // 否则再解析会变成 `String` + 无 Length → 被默认成 50，长文本列被截断。
                write_attr(
                    &mut out,
                    "DataType",
                    Some(if col.data_type == DataType::String && col.length < 0 {
                        "Text"
                    } else {
                        col.data_type.name()
                    }),
                );
                write_attr(&mut out, "RawType", col.raw_type.as_deref());
                write_attr(&mut out, "VectorType", col.vector_type.as_deref());
                if col.length > 0 {
                    write_attr(&mut out, "Length", Some(&col.length.to_string()));
                }
                if col.precision > 0 {
                    write_attr(&mut out, "Precision", Some(&col.precision.to_string()));
                }
                if col.scale > 0 {
                    write_attr(&mut out, "Scale", Some(&col.scale.to_string()));
                }
                if col.identity {
                    write_attr(&mut out, "Identity", Some("True"));
                }
                if col.primary_key {
                    write_attr(&mut out, "PrimaryKey", Some("True"));
                }
                if col.master {
                    write_attr(&mut out, "Master", Some("True"));
                }
                if col.nullable {
                    write_attr(&mut out, "Nullable", Some("True"));
                }
                write_attr(&mut out, "DefaultValue", col.default_value.as_deref());
                write_attr(&mut out, "Type", col.enum_type.as_deref());
                write_attr(&mut out, "DataScale", col.data_scale.as_deref());
                write_attr(&mut out, "Map", col.map.as_deref());
                write_attr(&mut out, "ShowIn", col.show_in.as_deref());
                write_attr(&mut out, "Model", col.model.as_deref());
                write_attr(&mut out, "Category", col.category.as_deref());
                write_attr(&mut out, "ItemType", col.item_type.as_deref());
                if let Some(uc) = col.using_cache {
                    write_attr(
                        &mut out,
                        "UsingCache",
                        Some(if uc { "True" } else { "False" }),
                    );
                }
                write_attr(&mut out, "Description", Some(&col.description));
                // 未识别的属性原样回写（含 C# 模型里拼写错误的 `Lengt`）
                for (k, v) in &col.extra {
                    write_attr(&mut out, k, Some(v.as_str()));
                }
                out.push_str(" />\n");
            }
            out.push_str("      </Columns>\n");

            if !table.indexes.is_empty() {
                out.push_str("      <Indexes>\n");
                for idx in &table.indexes {
                    out.push_str("        <Index");
                    write_attr(&mut out, "Name", idx.name.as_deref());
                    write_attr(&mut out, "Columns", Some(&idx.columns.join(",")));
                    if idx.unique {
                        write_attr(&mut out, "Unique", Some("True"));
                    }
                    write_attr(&mut out, "Expression", idx.expression.as_deref());
                    if idx.method != IndexMethod::BTree {
                        write_attr(&mut out, "Type", Some(idx.method.name()));
                    }
                    write_attr(&mut out, "Where", idx.where_clause.as_deref());
                    write_attr(&mut out, "Metric", idx.metric.as_deref());
                    if let Some(v) = idx.m {
                        write_attr(&mut out, "M", Some(&v.to_string()));
                    }
                    if let Some(v) = idx.ef_construction {
                        write_attr(&mut out, "EfConstruction", Some(&v.to_string()));
                    }
                    if let Some(v) = idx.nlist {
                        write_attr(&mut out, "Nlist", Some(&v.to_string()));
                    }
                    write_attr(&mut out, "Quantization", idx.quantization.as_deref());
                    out.push_str(" />\n");
                }
                out.push_str("      </Indexes>\n");
            }

            out.push_str("    </Table>\n");
        }
        out.push_str("  </Tables>\n");
        out.push_str("</EntityModel>\n");
        out
    }
}

/// 解析 `<Option>` 子元素（每个子元素的局部名即键名）。
fn parse_options(node: &Node, options: &mut ModelOptions) {
    for child in node.children().filter(Node::is_element) {
        let key = child.tag_name().name().to_string();
        let value = child.text().unwrap_or("").trim().to_string();
        options.raw.insert(key, value);
    }
}

/// 解析 `<Table>`。
fn parse_table(node: &Node) -> Result<TableMeta> {
    let name = attr_string(node, "Name")
        .ok_or_else(|| Error::Model("存在缺少 Name 属性的 Table".to_string()))?;
    let table_name = attr_string(node, "TableName").unwrap_or_else(|| name.clone());
    // 视图：显式 IsView，或实体名以 `#` 开头（与 C# `bt.IsView || bt.Name[0] == '#'` 一致）
    let is_view = attr_string(node, "IsView")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
        .unwrap_or(false)
        || name.starts_with('#');

    let mut table = TableMeta {
        name,
        table_name,
        description: attr_string(node, "Description").unwrap_or_default(),
        conn_name: attr_string(node, "ConnName"),
        base_type: attr_string(node, "BaseType"),
        migration: attr_string(node, "Migration").and_then(|v| Migration::parse(&v)),
        insert_only: attr_string(node, "InsertOnly")
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
            .unwrap_or(false),
        is_view,
        // 实体缓存阀值：缺省 1000；含时序分表列的表强制不缓存（对齐 C# `EntityBuilder.Prepare`）
        max_cache_count: attr_string(node, "MaxCacheCount")
            .and_then(|v| v.trim().parse::<i32>().ok())
            .unwrap_or(1000),
        columns: Vec::new(),
        indexes: Vec::new(),
        audit_columns: OnceLock::new(),
        extra: collect_extra(
            node,
            &[
                "Name",
                "TableName",
                "Description",
                "ConnName",
                "BaseType",
                "Migration",
                "InsertOnly",
                "IsView",
                "MaxCacheCount",
            ],
        ),
    };

    for child in node.children().filter(Node::is_element) {
        match child.tag_name().name() {
            "Columns" => {
                for col_node in child.children().filter(Node::is_element) {
                    if col_node.tag_name().name() == "Column" {
                        table.columns.push(parse_column(&col_node, &table.name)?);
                    }
                }
            }
            "Indexes" => {
                for idx_node in child.children().filter(Node::is_element) {
                    if idx_node.tag_name().name() == "Index" {
                        let idx = parse_index(&idx_node)?;
                        // 表达式索引在库里读不回表达式（`information_schema.STATISTICS.COLUMN_NAME` 为 NULL），
                        // 只能按名字做幂等比对，因此必须显式命名
                        if idx.expression.is_some() && idx.name.is_none() {
                            return Err(Error::Model(format!(
                                "表 {} 存在缺少 Name 的表达式索引：Expression 索引必须显式指定 Name（否则无法幂等比对）",
                                table.name
                            )));
                        }
                        table.indexes.push(idx);
                    }
                }
            }
            _ => {}
        }
    }

    if table.columns.is_empty() {
        return Err(Error::Model(format!("表 {} 没有任何列定义", table.name)));
    }

    // 大表（时序/时序分表）不参与实体缓存（对齐 C# `EntityBuilder.Prepare`：MaxCacheCount = 0）
    if table.max_cache_count > 0
        && table.columns.iter().any(|c| {
            c.data_scale.as_deref().is_some_and(|s| {
                let s = s.trim().to_ascii_lowercase();
                s == "time" || s.starts_with("time:") || s.starts_with("timeshard:")
            })
        })
    {
        table.max_cache_count = 0;
    }

    Ok(table)
}

/// 解析 `<Column>`。
fn parse_column(node: &Node, table_name: &str) -> Result<ColumnMeta> {
    let name = attr_string(node, "Name")
        .ok_or_else(|| Error::Model(format!("表 {table_name} 中存在缺少 Name 属性的 Column")))?;
    let type_text = attr_string(node, "DataType")
        .ok_or_else(|| Error::Model(format!("表 {table_name} 的列 {name} 缺少 DataType 属性")))?;
    let data_type = DataType::from_name(&type_text)
        .map_err(|e| Error::Model(format!("表 {table_name} 的列 {name}：{e}")))?;

    // 显式 `Text` 与 `String` 都映射到 `.string`，但建表语义相反：
    // `String` 未写 Length → XCode 默认 50（varchar）；`Text` → 不限长（longtext）。
    // 用 `-1` 记住「显式 Text」，否则 effective_length 会把长文本列缩成 50。
    let declared_len = attr_i32(node, "Length");
    let is_text = type_text.trim().eq_ignore_ascii_case("text");
    let length = if declared_len > 0 {
        declared_len
    } else if is_text {
        -1
    } else {
        declared_len
    };

    Ok(ColumnMeta {
        name,
        column_name: attr_string(node, "ColumnName"),
        data_type,
        raw_type: attr_string(node, "RawType"),
        vector_type: attr_string(node, "VectorType"),
        length,
        precision: attr_i32(node, "Precision"),
        scale: attr_i32(node, "Scale"),
        identity: attr_bool(node, "Identity"),
        primary_key: attr_bool(node, "PrimaryKey"),
        master: attr_bool(node, "Master"),
        nullable: attr_bool(node, "Nullable"),
        default_value: attr_string(node, "DefaultValue"),
        description: attr_string(node, "Description").unwrap_or_default(),
        enum_type: attr_string(node, "Type"),
        data_scale: attr_string(node, "DataScale"),
        map: attr_string(node, "Map"),
        show_in: attr_string(node, "ShowIn"),
        model: attr_string(node, "Model"),
        category: attr_string(node, "Category"),
        item_type: attr_string(node, "ItemType"),
        using_cache: attr_opt_bool(node, "UsingCache"),
        extra: collect_extra(
            node,
            &[
                "Name",
                "ColumnName",
                "DataType",
                "RawType",
                "VectorType",
                "Length",
                "Precision",
                "Scale",
                "Identity",
                "PrimaryKey",
                "Master",
                "Nullable",
                "DefaultValue",
                "Type",
                "DataScale",
                "Map",
                "ShowIn",
                "Model",
                "Description",
                "Category",
                "ItemType",
                "UsingCache",
            ],
        ),
    })
}

/// 解析 `<Index>`。
fn parse_index(node: &Node) -> Result<IndexMeta> {
    let columns = attr_string(node, "Columns")
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    // `Type` 写了就必须认得：静默按 B-tree 建会生成与预期完全不同的索引
    let method = match attr_string(node, "Type") {
        Some(text) => IndexMethod::parse(&text).ok_or_else(|| {
            Error::Model(format!(
                "索引 {} 的 Type=\"{text}\" 无法识别（支持：BTree / FullText / HNSW / IVF）",
                attr_string(node, "Name").unwrap_or_default()
            ))
        })?,
        None => IndexMethod::BTree,
    };

    Ok(IndexMeta {
        name: attr_string(node, "Name"),
        columns,
        unique: attr_bool(node, "Unique"),
        expression: attr_string(node, "Expression"),
        method,
        where_clause: attr_string(node, "Where"),
        metric: attr_string(node, "Metric"),
        m: attr_opt_i32(node, "M"),
        ef_construction: attr_opt_i32(node, "EfConstruction"),
        nlist: attr_opt_i32(node, "Nlist"),
        quantization: attr_string(node, "Quantization"),
    })
}

/// 读取字符串属性（空串视为 None）。
fn attr_string(node: &Node, name: &str) -> Option<String> {
    node.attribute(name)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// 读取整数属性（缺省 0）。
fn attr_i32(node: &Node, name: &str) -> i32 {
    node.attribute(name)
        .and_then(|v| v.trim().parse::<i32>().ok())
        .unwrap_or(0)
}

/// 读取可选整数属性（缺省 None）。
fn attr_opt_i32(node: &Node, name: &str) -> Option<i32> {
    node.attribute(name)
        .and_then(|v| v.trim().parse::<i32>().ok())
}

/// 读取布尔属性（与 XCode 一致：True/False，缺省 false）。
fn attr_bool(node: &Node, name: &str) -> bool {
    node.attribute(name)
        .map(|v| v.trim().eq_ignore_ascii_case("true") || v.trim() == "1")
        .unwrap_or(false)
}

/// 读取可选布尔属性（缺省 None，用于需要区分“未指定”与“False”的属性，如 `UsingCache`）。
fn attr_opt_bool(node: &Node, name: &str) -> Option<bool> {
    node.attribute(name)
        .map(|v| v.trim().eq_ignore_ascii_case("true") || v.trim() == "1")
}

/// 收集节点上**未被显式解析**的其余属性，原样保留。
///
/// 目的：C# Model 新增属性（或像 `Lengt` 这种拼写错误）时，解析→写出往返不丢，
/// 保证 C# / Rust 两侧模型文件语义一致。
fn collect_extra(node: &Node, known: &[&str]) -> Vec<(String, String)> {
    node.attributes()
        .filter(|a| !known.iter().any(|k| a.name().eq_ignore_ascii_case(k)))
        .map(|a| (a.name().to_string(), a.value().to_string()))
        .collect()
}

/// 写出属性（值为 None 时跳过）。
fn write_attr(out: &mut String, name: &str, value: Option<&str>) {
    if let Some(v) = value
        && !v.is_empty()
    {
        out.push_str(&format!(" {name}=\"{}\"", escape_attr(v)));
    }
}

/// 拼装 Table 的 Name/TableName/ConnName 属性。
fn write_name_and_table_name(table: &TableMeta) -> String {
    let mut s = format!(" Name=\"{}\"", escape_attr(&table.name));
    if !table.table_name.is_empty() && table.table_name != table.name {
        s.push_str(&format!(
            " TableName=\"{}\"",
            escape_attr(&table.table_name)
        ));
    }
    if let Some(conn) = &table.conn_name {
        s.push_str(&format!(" ConnName=\"{}\"", escape_attr(conn)));
    }
    if let Some(base_type) = &table.base_type {
        s.push_str(&format!(" BaseType=\"{}\"", escape_attr(base_type)));
    }
    // 表级迁移档位（收紧）：仅显式配置时写出，保证解析→写出→解析往返一致
    if let Some(migration) = table.migration {
        s.push_str(&format!(" Migration=\"{}\"", migration.name()));
    }
    // 仅插入表（日志/记录/事件表）：与 C# `InsertOnly` 同名字段
    if table.insert_only {
        s.push_str(" InsertOnly=\"true\"");
    }
    // 视图表（禁增删改 + 跳过结构迁移）
    if table.is_view {
        s.push_str(" IsView=\"true\"");
    }
    // 实体缓存阀值：仅非缺省（1000）时写出，保证往返一致
    if table.max_cache_count != 1000 {
        s.push_str(&format!(" MaxCacheCount=\"{}\"", table.max_cache_count));
    }
    // 未识别的属性原样回写（如 C# 的 `IgnoreNameCase`）
    for (k, v) in &table.extra {
        s.push_str(&format!(" {}=\"{}\"", k, escape_attr(v)));
    }
    s
}

/// XML 属性转义。
fn escape_attr(v: &str) -> String {
    // `>` 在属性值里不是必须转义的（XML 规范只要求 `&`、`<` 与引号），
    // 不转义可让 JSON 路径表达式保持可读：`Expression="Payload->'$.tags'"`
    v.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('"', "&quot;")
}

/// XML 文本转义。
fn escape_text(v: &str) -> String {
    v.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MySQL utf8mb4 下 `varchar(n)` 占 4n 字节；整表超过 65535 字节会在建表/加列时报
    /// `ERROR 1118 Row size too large`（实际事故：varchar(16000) 叠加已有列）。
    #[test]
    fn mysql_row_size_guard_blocks_wide_varchar() {
        // 单列 varchar(16000)=64002 尚不超限；与已有 varchar(1000) 叠加即 68032 > 65535
        let wide = r#"<EntityModel><Tables><Table Name="T" TableName="T_Wide">
          <Columns>
            <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
            <Column Name="Big" DataType="String" Length="16000" Nullable="True" />
            <Column Name="Extra" DataType="String" Length="1000" Nullable="True" />
            <Column Name="Note" DataType="String" Nullable="True" />
          </Columns></Table></Tables></EntityModel>"#;
        let model = EntityModel::parse(wide).unwrap();
        let issues = model.mysql_row_size_issues();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(
            issues[0].contains("Big(16000)"),
            "应点名超宽列：{}",
            issues[0]
        );
        assert!(issues[0].contains("65535"), "应说明上限：{}", issues[0]);

        // 改成显式 Text（`DataType="Text"` → MySQL LONGTEXT，行内只占指针）后通过
        let fixed = wide.replace(
            "DataType=\"String\" Length=\"16000\"",
            "DataType=\"Text\"",
        );
        let model = EntityModel::parse(&fixed).unwrap();
        assert!(model.mysql_row_size_issues().is_empty());
        let big = model.tables[0].column("Big").unwrap();
        assert_eq!(big.mysql_row_bytes(), 20, "Text 只计指针");
        assert!(!big.is_wide_varchar());
    }

    #[test]
    fn wide_varchar_threshold_is_2000_chars() {
        let xml = |len: i32| {
            format!(
                r#"<EntityModel><Tables><Table Name="T" TableName="T_x"><Columns>
                   <Column Name="A" DataType="String" Length="{len}" Nullable="True" />
                 </Columns></Table></Tables></EntityModel>"#
            )
        };
        let model = EntityModel::parse(&xml(MYSQL_SAFE_VARCHAR_CHARS)).unwrap();
        assert!(!model.tables[0].column("A").unwrap().is_wide_varchar());
        let model = EntityModel::parse(&xml(MYSQL_SAFE_VARCHAR_CHARS + 1)).unwrap();
        assert!(model.tables[0].column("A").unwrap().is_wide_varchar());
        // 单列 2000 字符 ≈ 8002 字节，远低于整行上限
        assert!(model.tables[0].mysql_row_size_issue().is_none());
    }

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<EntityModel xmlns="https://newlifex.com/Model202509.xsd" Version="1.0" ModelVersion="2.0">
  <Option>
    <Namespace>Demo.Entity</Namespace>
    <ConnName>DH</ConnName>
    <Output>.\</Output>
  </Option>
  <Tables>
    <Table Name="Order" TableName="DH_Order" Description="订单">
      <Columns>
        <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" Description="编号" />
        <Column Name="Code" DataType="String" Master="True" Nullable="True" Length="50" Description="单号" />
        <Column Name="Amount" DataType="Decimal" Precision="18" Scale="4" Description="金额" />
        <Column Name="CreateTime" DataType="DateTime" Description="创建时间" />
      </Columns>
      <Indexes>
        <Index Columns="Code" Unique="True" />
      </Indexes>
    </Table>
  </Tables>
</EntityModel>"#;

    /// 测试固件：生产 WMS 模型快照样本（7 张真实表）
    ///
    /// 覆盖生产模型实际使用的全部 8 种数据类型：
    /// String / Int32 / DateTime / Decimal / Boolean / Int64 / Int16 / Double
    const SAMPLE_MODEL: &str = include_str!("../tests/fixtures/wms_model_sample.xml");

    #[test]
    fn parse_sample() {
        let model = EntityModel::parse(SAMPLE).unwrap();
        assert_eq!(model.options.namespace(), Some("Demo.Entity"));
        assert_eq!(model.options.conn_name(), Some("DH"));
        assert_eq!(model.tables.len(), 1);

        let t = &model.tables[0];
        assert_eq!(t.name, "Order");
        assert_eq!(t.effective_table_name(), "DH_Order");
        assert_eq!(t.columns.len(), 4);

        let id = t.column("Id").unwrap();
        assert!(id.identity && id.primary_key && !id.nullable);

        let code = t.column("code").unwrap(); // 忽略大小写
        assert_eq!(code.data_type, DataType::String);
        assert!(code.master && code.nullable);
        assert_eq!(code.length, 50);

        let amount = t.column("Amount").unwrap();
        assert_eq!(amount.data_type, DataType::Decimal);
        assert_eq!((amount.precision, amount.scale), (18, 4));

        assert_eq!(t.primary_keys().len(), 1);
        assert_eq!(t.identity().unwrap().name, "Id");
        assert_eq!(t.indexes.len(), 1);
        assert!(t.indexes[0].unique);
        assert_eq!(t.indexes[0].columns, vec!["Code"]);
    }

    #[test]
    fn parse_production_model_sample() {
        let model = EntityModel::parse(SAMPLE_MODEL).expect("固件模型应可解析");
        assert_eq!(model.tables.len(), 7, "固件应包含 7 张真实表");

        let total_columns: usize = model.tables.iter().map(|t| t.columns.len()).sum();
        assert!(total_columns >= 100, "列数量：{total_columns}");

        // 抽查一张表与关键语义
        let jly = model.table("JiLiYu").expect("应存在 JiLiYu 表");
        assert_eq!(jly.effective_table_name(), "DH_JiLiYu");
        let id = jly.column("Id").unwrap();
        assert!(id.identity && id.primary_key);
        assert!(!id.nullable, "未声明 Nullable 的列应为 NOT NULL");

        // 枚举类型与精度字段
        let dev = model.table("HardwareDevices").unwrap();
        assert_eq!(
            dev.column("HType").unwrap().enum_type.as_deref(),
            Some("Dto.HardwareType")
        );

        // 固件应完整覆盖生产模型使用的 8 种数据类型
        let mut kinds = std::collections::BTreeSet::new();
        for t in &model.tables {
            for c in &t.columns {
                kinds.insert(c.data_type);
            }
        }
        assert_eq!(kinds.len(), 8, "固件应覆盖全部 8 种类型：{:?}", kinds);
    }

    /// 可选全量回归：设置环境变量 `RCODE_MODEL` 指向任意 XCode Model.xml
    /// （例如生产完整模型）后执行，验证大模型解析能力。
    #[test]
    fn full_model_regression_when_configured() {
        let Ok(path) = std::env::var("RCODE_MODEL") else {
            eprintln!(
                "未设置 RCODE_MODEL，跳过全量模型回归（示例：$env:RCODE_MODEL=\"...\\Model.xml\"; cargo test full_model_regression）"
            );
            return;
        };

        let model = EntityModel::load(std::path::Path::new(&path)).expect("全量模型应可解析");
        assert!(!model.tables.is_empty(), "全量模型不应为空");
        let total: usize = model.tables.iter().map(|t| t.columns.len()).sum();
        eprintln!(
            "全量模型回归通过：{} 张表 / {} 列（{path}）",
            model.tables.len(),
            total
        );
    }

    #[test]
    fn xml_roundtrip() {
        let model = EntityModel::parse(SAMPLE).unwrap();
        let xml = model.to_xml();
        let again = EntityModel::parse(&xml).expect("写出的 XML 应能再次解析");
        assert_eq!(model, again, "解析 → 写出 → 解析 应完全一致");
    }

    #[test]
    fn table_migration_attribute_roundtrip() {
        // 表级迁移档位（收紧）：解析、写出、再解析保持一致
        let xml = r#"<EntityModel><Tables><Table Name="Order" TableName="DH_Order" Migration="Off">
          <Columns><Column Name="Id" DataType="Int32" PrimaryKey="True" /></Columns>
        </Table></Tables></EntityModel>"#;
        let model = EntityModel::parse(xml).unwrap();
        assert_eq!(model.tables[0].migration, Some(Migration::Off));
        let out = model.to_xml();
        assert!(out.contains("Migration=\"Off\""), "{out}");
        let again = EntityModel::parse(&out).unwrap();
        assert_eq!(again.tables[0].migration, Some(Migration::Off));

        // 未配置时不写出属性（保持模型文件干净）
        let xml2 = r#"<EntityModel><Tables><Table Name="T" TableName="T">
          <Columns><Column Name="Id" DataType="Int32" PrimaryKey="True" /></Columns>
        </Table></Tables></EntityModel>"#;
        let model2 = EntityModel::parse(xml2).unwrap();
        assert_eq!(model2.tables[0].migration, None);
        assert!(!model2.to_xml().contains("Migration="));

        // 模型级 Migration 配置（对应 XCodeSetting.Migration）
        let xml3 = r#"<EntityModel><Option><Migration>Full</Migration></Option><Tables>
          <Table Name="T" TableName="T">
          <Columns><Column Name="Id" DataType="Int32" PrimaryKey="True" /></Columns>
        </Table></Tables></EntityModel>"#;
        let model3 = EntityModel::parse(xml3).unwrap();
        assert_eq!(model3.options.migration(), Some(Migration::Full));
    }

    #[test]
    fn xml_roundtrip_production_sample() {
        let model = EntityModel::parse(SAMPLE_MODEL).unwrap();
        let xml = model.to_xml();
        let again = EntityModel::parse(&xml).expect("生产模型样本写出后应能再次解析");
        assert_eq!(model.tables.len(), again.tables.len());
        assert_eq!(model.tables[0].columns, again.tables[0].columns);
    }

    /// C# Model 全属性保真：解析 → 写出 → 再解析，不得丢任何属性。
    ///
    /// 覆盖：表级 `BaseType`/`MaxCacheCount`/`IgnoreNameCase`（未显式解析→extra）、
    /// 列级 `Category`/`ItemType`/`UsingCache`、以及 C# 模型里拼写错误的 `Lengt`、
    /// 以及 `<Indexes>`（Device.Code 等唯一索引靠它建）。
    #[test]
    fn csharp_model_attributes_are_preserved() {
        let xml = r#"<EntityModel>
  <Tables>
    <Table Name="Device" TableName="Device" Description="设备" BaseType="EntityTree" MaxCacheCount="0" IgnoreNameCase="False">
      <Columns>
        <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" Description="编号" />
        <Column Name="Uuid" DataType="String" Length="200" UsingCache="False" ItemType="file" Category="扩展" Description="唯一标识" />
        <Column Name="Remark" DataType="String" Lengt="100" Description="备注" />
      </Columns>
      <Indexes>
        <Index Columns="Uuid" Unique="True" />
        <Index Columns="Category,Length" />
      </Indexes>
    </Table>
  </Tables>
</EntityModel>"#;

        let first = EntityModel::parse(xml).unwrap();
        let out = first.to_xml();
        let second = EntityModel::parse(&out).expect("写出的 XML 应能再次解析");

        // 整体往返一致
        assert_eq!(first, second, "解析 → 写出 → 解析 应完全一致");

        let table = &second.tables[0];
        assert_eq!(table.base_type.as_deref(), Some("EntityTree"));
        assert_eq!(table.max_cache_count, 0);
        assert!(
            table
                .extra
                .iter()
                .any(|(k, v)| k == "IgnoreNameCase" && v == "False"),
            "未显式解析的表属性应进 extra 保真：{:?}",
            table.extra
        );

        let uuid = table.column("Uuid").unwrap();
        assert_eq!(uuid.using_cache, Some(false));
        assert_eq!(uuid.item_type.as_deref(), Some("file"));
        assert_eq!(uuid.category.as_deref(), Some("扩展"));

        // 拼写错误的属性也必须原样保留（不擅自当作 Length）
        let remark = table.column("Remark").unwrap();
        assert_eq!(remark.length, 0, "`Lengt` 不是 Length，不应被当作长度");
        assert!(
            remark.extra.iter().any(|(k, v)| k == "Lengt" && v == "100"),
            "未知/拼错属性应进 extra：{:?}",
            remark.extra
        );

        // 索引（含唯一）
        assert_eq!(table.indexes.len(), 2);
        assert!(table.indexes[0].unique);
        assert_eq!(table.indexes[0].columns, vec!["Uuid".to_string()]);
        assert_eq!(
            table.indexes[1].columns,
            vec!["Category".to_string(), "Length".to_string()]
        );
    }

    #[test]
    fn subset_by_name() {
        let model = EntityModel::parse(SAMPLE_MODEL).unwrap();
        let sub = model.subset(&["JiLiYu", "DH_VerifyCode"]);
        assert_eq!(sub.tables.len(), 2); // 实体名与表名均可作为筛选条件
        assert_eq!(sub.tables[0].name, "JiLiYu");
    }

    /// 「表在哪个连接」只有一条规则：表级 `ConnName` 优先，否则模型级；两级都没配 = 归调用方的连接。
    ///
    /// 建表（`sync_schema_for`）、面板按连接看表、迁移「只处理本库的表」都必须同一口径，
    /// 所以这里守住三种情形，防止消费方再各自复制一份。
    #[test]
    fn table_conn_prefers_table_level_then_model_level() {
        let xml = r#"<EntityModel>
  <Option><ConnName>Proxy</ConnName></Option>
  <Tables>
    <Table Name="Usage" TableName="DH_Usage">
      <Columns><Column Name="Id" DataType="Int32" PrimaryKey="True" /></Columns>
    </Table>
    <Table Name="UserEx" TableName="DH_UserEx" ConnName="DH">
      <Columns><Column Name="Id" DataType="Int32" PrimaryKey="True" /></Columns>
    </Table>
  </Tables>
</EntityModel>"#;
        let model = EntityModel::parse(xml).unwrap();
        assert_eq!(model.model_conn(), Some("Proxy"));

        let usage = model.table("Usage").unwrap();
        let user_ex = model.table("DH_UserEx").unwrap();

        // 表级优先：UserEx 归 DH，尽管模型级是 Proxy
        assert_eq!(model.table_conn(user_ex), Some("DH"));
        assert_eq!(model.table_conn(usage), Some("Proxy"));

        // 归属判定与「按连接取表」一致（连接名忽略大小写）
        assert!(model.table_belongs_to_conn(usage, "proxy"));
        assert!(!model.table_belongs_to_conn(usage, "DH"));
        assert!(model.table_belongs_to_conn(user_ex, "dh"));
        assert!(!model.table_belongs_to_conn(user_ex, "Proxy"));

        let of_proxy: Vec<_> = model
            .tables_of_conn("Proxy")
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(of_proxy, vec!["Usage"]);
        let of_dh: Vec<_> = model
            .tables_of_conn("DH")
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(of_dh, vec!["UserEx"]);

        // 两级都没配：由调用方的默认连接代管（不丢表）
        let plain = EntityModel::parse(
            r#"<EntityModel><Tables><Table Name="Only">
              <Columns><Column Name="Id" DataType="Int32" /></Columns></Table></Tables></EntityModel>"#,
        )
        .unwrap();
        assert_eq!(plain.model_conn(), None);
        assert_eq!(plain.table_conn(&plain.tables[0]), None);
        assert!(plain.table_belongs_to_conn(&plain.tables[0], "Whatever"));
        assert_eq!(plain.tables_of_conn("Whatever").len(), 1);
    }

    #[test]
    fn bad_inputs_are_reported() {
        assert!(matches!(EntityModel::parse("<Foo/>"), Err(Error::Xml(_))));
        assert!(matches!(EntityModel::parse("not xml"), Err(Error::Xml(_))));

        let missing_type = r#"<EntityModel><Tables><Table Name="T">
            <Columns><Column Name="A"/></Columns></Table></Tables></EntityModel>"#;
        let err = EntityModel::parse(missing_type).unwrap_err().to_string();
        assert!(err.contains("DataType"), "{err}");

        let bad_type = r#"<EntityModel><Tables><Table Name="T">
            <Columns><Column Name="A" DataType="Guid"/></Columns></Table></Tables></EntityModel>"#;
        assert!(EntityModel::parse(bad_type).is_err());
    }

    /// 表达式索引（JSON 函数索引 / 多值索引）：解析、写出往返，且必须显式命名。
    #[test]
    fn expression_index_roundtrip_and_requires_name() {
        let xml = r#"<EntityModel><Tables><Table Name="Doc" TableName="doc">
  <Columns>
    <Column Name="Id" DataType="Int32" PrimaryKey="True" />
    <Column Name="Payload" DataType="Json" />
  </Columns>
  <Indexes>
    <Index Name="ix_doc_tags" Expression="CAST(Payload->'$.tags' AS CHAR(20) ARRAY)" />
    <Index Columns="Id" />
  </Indexes>
</Table></Tables></EntityModel>"#;
        let model = EntityModel::parse(xml).unwrap();
        let indexes = &model.tables[0].indexes;
        assert_eq!(indexes.len(), 2);
        assert_eq!(indexes[0].name.as_deref(), Some("ix_doc_tags"));
        assert!(indexes[0].columns.is_empty(), "表达式索引不按列名建");
        assert!(
            indexes[0]
                .expression
                .as_deref()
                .is_some_and(|e| e.contains("ARRAY")),
            "{:?}",
            indexes[0].expression
        );
        // 普通列索引不受影响
        assert!(indexes[1].expression.is_none());
        assert_eq!(indexes[1].columns, vec!["Id".to_string()]);

        // 往返：Expression 属性必须原样保留
        let out = model.to_xml();
        assert!(out.contains(r#"Expression="CAST(Payload->'$.tags' AS CHAR(20) ARRAY)""#), "{out}");
        let again = EntityModel::parse(&out).unwrap();
        assert_eq!(
            again.tables[0].indexes[0].expression,
            indexes[0].expression
        );

        // 缺少 Name 的表达式索引无法按名字幂等比对，解析阶段直接拒绝
        let unnamed = r#"<EntityModel><Tables><Table Name="Doc">
  <Columns><Column Name="Id" DataType="Int32" PrimaryKey="True" /></Columns>
  <Indexes><Index Expression="UPPER(Id)" /></Indexes>
</Table></Tables></EntityModel>"#;
        let err = EntityModel::parse(unnamed).unwrap_err().to_string();
        assert!(err.contains("Name"), "{err}");
    }

    /// wodenbase 扩展：`<Column DataType="Vector">` 与 `<Index Type="HNSW" … Where="…">` 的解析与往返。
    #[test]
    fn wodenbase_vector_column_and_extension_index_roundtrip() {
        let xml = r#"<EntityModel><Tables><Table Name="Doc" TableName="DH_Doc">
  <Columns>
    <Column Name="Id" DataType="Int32" PrimaryKey="True" />
    <Column Name="Emb" DataType="Vector" Length="768" VectorType="FLOAT16" />
    <Column Name="Body" DataType="Text" Nullable="True" />
    <Column Name="Active" DataType="Int32" />
  </Columns>
  <Indexes>
    <Index Name="ix_doc_emb" Columns="Emb" Type="HNSW" Metric="Cosine" M="16" EfConstruction="200" Quantization="sq8" />
    <Index Name="ix_doc_body" Columns="Body" Type="FullText" />
    <Index Name="ix_doc_active" Columns="Active" Where="Active = 1" />
  </Indexes>
</Table></Tables></EntityModel>"#;
        let model = EntityModel::parse(xml).unwrap();
        let table = &model.tables[0];
        let emb = table.column("Emb").unwrap();
        assert_eq!(emb.data_type, DataType::Vector);
        assert_eq!(emb.length, 768);
        assert_eq!(emb.vector_type.as_deref(), Some("FLOAT16"));

        let idx = &table.indexes[0];
        assert_eq!(idx.method, crate::model::IndexMethod::Hnsw);
        assert_eq!(idx.metric.as_deref(), Some("Cosine"));
        assert_eq!(idx.m, Some(16));
        assert_eq!(idx.ef_construction, Some(200));
        assert_eq!(idx.quantization.as_deref(), Some("sq8"));
        assert_eq!(table.indexes[1].method, crate::model::IndexMethod::FullText);
        assert_eq!(table.indexes[2].where_clause.as_deref(), Some("Active = 1"));
        assert_eq!(table.indexes[2].method, crate::model::IndexMethod::BTree);

        // 往返：扩展属性全部保留
        let out = model.to_xml();
        let again = EntityModel::parse(&out).unwrap();
        assert_eq!(again.tables[0].indexes, table.indexes);
        assert_eq!(
            again.tables[0].column("Emb").unwrap().vector_type.as_deref(),
            Some("FLOAT16")
        );

        // 不认识的 Type 必须报错（不能静默按 B-tree 建）
        let bad = r#"<EntityModel><Tables><Table Name="Doc">
  <Columns><Column Name="Id" DataType="Int32" PrimaryKey="True" /></Columns>
  <Indexes><Index Name="ix_bad" Columns="Id" Type="Bogus" /></Indexes>
</Table></Tables></EntityModel>"#;
        let err = EntityModel::parse(bad).unwrap_err().to_string();
        assert!(err.contains("Type"), "{err}");
    }
}
