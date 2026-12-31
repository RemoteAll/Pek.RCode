# pek-rcode — DH.NCode（XCode ORM）的 Rust 实现

> **⚠️ 使用本库的项目，开工前先读 [`docs/使用规范.md`](docs/使用规范.md)**
> （实体写法、读写分离、批量写、缓存边界、性能红线、常见错误对照与接入检查清单）。

Pek 生态的 Rust 数据中间件（独立项目）：让 C#/.NET 项目（DH.NCode 技术栈）能够**渐进迁移**到 Rust——
两边**共用同一份 `Model.xml`**、**共用同一个数据库**，业务可以一个用例一个用例地从 C# 搬到 Rust，而不是推倒重来。

```
┌─────────────────────────┐        ┌─────────────────────────┐
│  C# 现有系统（DH.NCode） │        │  Rust 新代码（Pek.RCode）  │
│  Entity / DAL / CRUD    │  共享  │  model / dal / CRUD     │
└───────────┬─────────────┘        └───────────┬─────────────┘
            │        Model.xml（唯一事实来源）    │
            └───────────────┬───────────────────┘
                            ▼
                   数据库（SQLite / MySQL / …）
```

---

## 一、当前能力（v0.1.0）

| 模块 | 对应 DH.NCode | 状态 |
|------|---------------|------|
| `model` | `Model.xml` / `EntityModel` | ✅ 解析 + 写出（往返一致） |
| `types` | `DataType`（CLR 类型名） | ✅ `Boolean/Byte/Int16/Int32/Int64/Single/Double/Decimal/String/DateTime/Binary/Json` |
| `value` | 字段值 / `DbType` 转换 | ✅ 含 Decimal 精确值、XCode 格式时间文本（7 位小数秒） |
| `dialect` | 各 `DbBase` 子类（SQLite.cs / MySql.cs / …） | ✅ **16 种库**的类型映射 / DDL / 分页 / 自增 / 标识符与占位符 |
| `session` | `IDbSession` | ✅ 抽象就绪，驱动可插拔 |
| `sqlite` | `SQLite.cs` | ✅ **可执行**（rusqlite 内嵌，无外部依赖） |
| `mysql` | `MySql.cs` | ✅ **可执行**（mysql crate，纯 Rust；连接串与 XCode 一致；TLS 已启用：Preferred 缺省可回退，Required/VerifyCA/VerifyFull 强制） |
| `mssql` | `SqlServer.cs` | ✅ **可执行**（tiberius，纯 Rust TDS；同步接口内部维护专用 tokio 运行时） |
| `postgres` | `PostgreSQL.cs` | ✅ **可执行**（postgres crate；HighGo/金仓/VastBase 同协议直接复用，支持 `Search Path` 连接参数） |
| `oracle` | `Oracle.cs` | ✅ **可执行**（oracle crate / OCI；运行时需 Instant Client；自增用序列 `SEQ_{表名}`） |
| `duckdb` | `DuckDb.cs` | ✅ **可执行**（duckdb crate 内嵌引擎；`--features duckdb`，需 CMake 工具链） |
| `clickhouse` | `ClickHouse.cs` | ✅ **可执行**（HTTP 接口 `:8123`，`TSVWithNamesAndTypes`） |
| `tdengine` | `TDengine.cs` | ✅ **可执行**（REST 接口 `:6041`） |
| `influxdb` | `Influx.cs` | ✅ **可执行**（1.x 行协议写入 + InfluxQL 查询） |
| `hana` | `SapHana.cs` | ✅ **可执行**（hdbconnect，原生 hdb:// 连接） |
| `firebird` | `Firebird.cs` | ✅ **可执行**（rsfbclient 动态加载 fbclient.dll；Remote/Embedded 双模式） |
| `odbc` | `Db2.cs` / `DaMeng.cs` / `Iris.cs` / `Access.cs` | ✅ **可执行**（odbc-api 桥：DB2 / 达梦 / IRIS / Access） |
| `mongodb` | `MongoDb.cs` | ✅ **可执行**（SQL 子集翻译为文档操作；无独立查询语言） |
| `surreal` | —（DH.NCode 无对应类） | ✅ **可执行**（**默认 WebSocket `/rpc`**，`Transport=http` 可强制 HTTP `POST /sql`；直发 **SurrealQL**：`DEFINE TABLE/FIELD/INDEX/SEQUENCE`、`START n LIMIT m`、HNSW/FullText 索引；`INFO FOR DB/TABLE` 反向工程；WS 下支持真交互事务） |
| `http` / `rt` | — | 内部公共层：HTTP 驱动共用传输层、异步驱动共用 tokio 运行时 |
| `sqlbuild` | `InsertBuilder` / `SelectBuilder` | ✅ INSERT/UPDATE/DELETE/SELECT/COUNT |
| `query` | `WhereExpression` / `PageParameter` | ✅ 链式条件 + 分页/取前 N |
| `dal` | `DAL` / 迁移 Migration | ✅ 连接串解析、结构同步按档位（`Off`/`ReadOnly`/`On`/`Full`，**Full 才允许修改/删除**）、结构比对 `diff_schema`（差异报告 + 补齐/改删脚本导出）、实体表操作 |
| `pool` | `ConnectionPool` | ✅ 会话连接池（按连接串共享；Min=CPU(2–8)/Max=1000/空闲 30s；`Pooling=false` 关闭） |
| `async_dal` | `IAsyncDbSession` / `*Async` | ✅ 异步门面（tokio `spawn_blocking` 包装全驱动；`run`/`with_session` 覆盖全部同步 API） |
| `catalog` | 各 `DbBase.OnGetTables` 元数据 | ✅ 全驱动目录读取（表/列/索引；MongoDB 除外；Access 走 ODBC 元数据） |
| `cache` | `XCode.Cache`（`Meta.Cache` / `Meta.SingleCache`） | ✅ 整表实体缓存 + 单对象缓存（默认 60s 过期；**一致性模式可选**——默认 `Blocking` 过期即同步重载，或 `StaleWhileRevalidate` 允许短暂旧值；写入自动失效）；✅ Redis 版本号（feature `redis`，底层为 **Pek.RRedis** 自研客户端） |
| `reverse` | `DAL.GetTables`（反向工程） | ✅ 数据库 → `EntityModel` / `Model.xml`（**全部驱动**、含索引/唯一约束；`rcodegen --conn`） |
| `entity` | `Entity` 基类（对象实体） | ✅ `insert / save / update / delete / find / query / count`；**脏字段更新**（生成实体 `set_xxx` 登记脏列，`update` 只写变化列、无修改不发 SQL）；`AuditExt` 审计字段访问；`#[derive(Entity)]` 宏；分表变体 `insert_sharded` / `find_sharded` / `query_sharded` 等 |
| `batch` | `BatchFinder` / `EntityExtension`（批量写入） | ✅ 批量写入全清单：`insert_batch`（多行 VALUES）/ `insert_batch_sharded`（**分片提前计算、按（连接, 物理表）分组批量插入**，跨库自动路由）/ `insert_ignore_batch` / `replace_batch` / `upsert_batch` / `upsert_batch_sharded`（On Conflict 多行 Upsert）/ `update_batch` / `update_batch_sharded` / `save_batch` / `save_batch_sharded`（新增合并批插、已存在逐条更新，对齐 `Save(list)`）/ `delete_batch` / `delete_batch_sharded`（主键 `IN` 分批）/ `TableRef::delete_where_batched`（C# 分批删除矩阵：LIMIT/TOP/ctid/ROWID/rowid，默认 10000/批 + 100ms 间隔）；导航批量装载 `load_ones` / `load_manys`（`BatchLoadNavigations` 等价）；`enqueue_save` 入队 + `EntityQueue` 批量刷入（**`SaveAsync` 等价物**）；批量查找 `BatchFinder`（主键 `IN` 合并） |
| `shards` | `Shards/TimeShardPolicy`（`EntitySplit`） | ✅ 时间分表策略（`TablePolicy` / `ConnPolicy` / `Step` 模板与 C# 完全一致 + .NET 日期格式子集）；实体分表增删改查、**跨表查询/分页/计数/条件删除**、`auto_shard` 区间遍历、分表自动建表（对齐 C# `EntitySession.CheckTable`）；**自动分库执行**：连接注册表按连接名路由（对应 `DAL.AddConnStr` / `DAL.Create`），未注册连接名按 C# 规则自动落为 SQLite 库 |
| `snowflake` | `NewLife.Data.Snowflake` | ✅ 位结构与 C# 互通（1+41+10+12；`GetId` / `TryParse` 语义一致）：`now_id` / `new_id_at` / `id_at` / `parse`，进程级共享实例 `shared()` |
| `db_service` | `Services`（`DbServer` / `DbClient`） | ✅ 远程服务层 + HTTP 客户端；`/Db/Query` 为 **DbTable v3 二进制**（与 C# `DbClient` 双向互通，黄金样本逐字节验证）；配套 `provider=network` 驱动与 `examples/dbserver` 参考宿主 |
| `backup` | `DAL_Backup` / `DbPackage` | ✅ 单表备份/恢复（DbTable v3 文件、`.gz` 自动压缩）、多表 zip 包（`{连接名}.xml` + `{实体名}.table`）、跨库同步 `sync_table`/`sync_all`；**与 C# 备份文件互认** |
| `meta` | `DbMetaData` / `IMetaData` | ✅ 建库/删库/存在性、建表/删表、列增/改/删、索引建/删、表列注释（按方言，语句逐一对齐各驱动覆写） |
| `navigation` | `Navigation*` / `DataRowEntityAccessor` | ✅ 导航注册表（HasOne/HasMany）+ 装载 `load_one`/`load_many` + 行集→实体（`Entity::load`，同一能力面） |
| `simulation` | `Common/DataSimulation` | ✅ 造数压测（随机整型/字符串/时间 + 分批事务 + TPS） |
| `codegen` | `xcode` 命令（XCodeTool） | ✅ `Model.xml` → Rust **对象实体**（结构体 + `Entity` 实现 + `new()/Default`） |
| `rcodegen` 工具 | `xcode` 命令行 | ✅ 独立生成工具（`--list / --table / --kind entity,model,interface,biz / --dry-run / --force`；`--conn` 反向工程：库 → `Model.xml`；`biz` 业务扩展**永不覆盖**、只合并缺失区块） |

测试：**309 项全部通过**（库单测 259 + 集成 38 + 文档测试 12；另 1 项忽略——批量基准 `--ignored` 手动运行；`--features driver-pack` 库单测 282 项）；`--features duckdb`（内嵌引擎全链路）、`--features redis`（版本号，`RCODE_REDIS` 门控）、`--no-default-features --features tls-rustls`（rustls TLS 后端）等组合按特性门控增减用例；
MySQL / PostgreSQL / SQL Server / Oracle / network 端到端用例在有真实库/服务时自动启用），
其中包括生产模型快照固件（7 张真实表，覆盖全部 8 种数据类型）的端到端回归、
**对象实体（Entity）在 SQLite 与 MySQL / PostgreSQL / SQL Server / Oracle 各条链路的端到端用例**
（远端库侧用与 `rcodegen` 输出同构的实体，覆盖 insert/save 新增与更新双分支/find/query/count/delete/事务）、
以及用真实表（JiLiYu、VerifyCode）生成实体后的编译与运行验证；
DuckDB 在 `--features duckdb` 下用**内嵌真实引擎**跑通建序列/建表/增删改查/事务回滚全链路；
**实体缓存 / 单对象缓存**（命中、失效、过期重载）与**反向工程**（建库 → 反向 → 逐列对比 roundtrip）均有行为用例；
其余网络型数据库（ClickHouse/TDengine/InfluxDB/Hana/Firebird/ODBC 系列/MongoDB）提供值转换与语句翻译单测；
Redis 版本号用例（`--features redis`）底层为 **Pek.RRedis** 自研客户端（与 C# 同一 Redis 实例、同一字节格式）；
另可用环境变量 `RCODE_MODEL` 对完整生产 `Model.xml` 跑全量回归（见下文）。

### 与 DH.NCode 支持范围的对照

DH.NCode 内置的全部数据库驱动均已接入（provider 名称与 XCode 链接串一致）：

| 状态 | 数据库 |
|------|--------|
| ✅ 已接入驱动 | SQLite、MySQL/MariaDB、SQL Server、PostgreSQL（含 HighGo/瀚高、KingBase/金仓）、VastBase/海量（PostgreSQL 协议，独立驱动组件）、Oracle、DuckDB、ClickHouse、TDengine、InfluxDB、SAP HANA、Firebird、DB2、达梦（DaMeng）、IRIS、Access、MongoDB、NovaDb（复用 MySQL 协议）、**SurrealDB**（SurrealQL 原生，默认 WebSocket `/rpc`、HTTP `/sql` 回退，默认端口 8000）、**network**（XCode 远程服务协议：SQL 转发到远端 DbServer，服务端可为 C# `DbServer` 或本仓 `examples/dbserver`） |
| ⚠️ 边界 | `sqlce`（SSCE 已停止维护且无可行运行时；建议迁移 SQLite） |

---

## 二、快速开始

```rust
use pek_rcode::{Dal, EntityModel, Query, Where};

// 1) 复用 C# 项目中的 Model.xml（路径指向实体项目里的 Entity/Model.xml 即可）
let model = EntityModel::load(std::path::Path::new("Model.xml"))?;

// 2) 打开数据库：连接串与 XCode 格式一致（SQLite / MySQL 均可）
let dal = Dal::open_with_model("Data Source=..\\..\\Data\\DG.db;Provider=SQLite;ShowSql=false", model)?;
// 或 MySQL：
// let dal = Dal::open_with_model("Server=localhost;Port=3306;Database=mes;Uid=root;Pwd=***;provider=mysql;SslMode=None", model)?;

// 3) 同步结构：只做增量（建表 / 补列），不改不删
let report = dal.sync_schema()?;
println!("{report}");

// 4) 实体级增删改查
let table = dal.table("VerifyCode")?;
let mut session = dal.open_session()?;

let _ = table.insert(session.as_mut(), &[
    ("Key", "k-001".into()),
    ("Code", "123456".into()),
    ("CreateTime", chrono::Local::now().naive_local().into()),
])?;

let row = table.find_by_pk(session.as_mut(), &["k-001".into()])?;
println!("{row:?}");

let filter = Where::new().like("Code", "123%");
let total = table.count(session.as_mut(), Some(&filter))?;
let page = table.query(session.as_mut(), &Query::new().filter(filter).page(1, 20))?;
println!("共 {total} 条，本页 {} 条", page.len());
# Ok::<(), pek_rcode::Error>(())
```

运行测试与构建：

```powershell
cd G:\Code\Pek.Rust\Pek.RCode
cargo test          # 默认测试（含 SQLite + 固件回归 + 对象实体端到端；默认全驱动 + tls-native）
cargo test --features duckdb   # 额外交付 DuckDB 内嵌引擎的完整用例
cargo test --features redis    # 分布式缓存版本号（基于 Pek.RRedis；RCODE_REDIS 指向真实 Redis 时实机验证）
cargo test --features driver-pack   # 驱动包按需分发（DriverManager；含假组件源端到端用例）
cargo test --no-default-features --features "tls-rustls,all-drivers"   # rustls TLS 后端（PEM 客户端证书）
# 轻量消费方（如 tcp-scanner-server 仅用 SQLite+MySQL）：按驱动裁剪，构建更小更快
cargo check --no-default-features --features "driver-mysql,tls-native"
cargo clippy        # 零警告
```

### 测试数据与全量回归

- `tests/fixtures/wms_model_sample.xml`：生产模型快照固件（7 张真实表，覆盖全部 8 种数据类型），默认测试均基于它
- `tests/fixtures/dbtable_v3_sample.bin`：DbTable v3 二进制**黄金样本**（由真实 C# NewLife.Core `DbTable.ToPacket()` 生成；Rust 编解码与之逐字节双向验证）
- 需要验证**完整生产模型**（176 张表规模）时，用环境变量指向完整 `Model.xml`：

```powershell
$env:RCODE_MODEL = "<你的项目>\Entity\Model.xml"
cargo test full_model      # 解析全量模型 + 全部表同步到临时 SQLite 库验证
```

### 真实 SQLite 历史库兼容性验证（副本）

用生产历史库的**副本**验证与 C#/.NET 端“共库”的能力：既存表全部可读、增量同步零破坏、抽样 CRUD：

```powershell
Copy-Item <生产库> $env:TEMP\DG-live-copy.db -Force
$env:RCODE_LIVE_DB = "$env:TEMP\DG-live-copy.db"   # 测试内置防呆：拒绝 BinWeb 生产路径
$env:RCODE_MODEL   = "<你的项目>\Entity\Model.xml"
cargo test --test live_sqlite_e2e -- --nocapture
```

实测结果（2026-09-27，本仓库历史业务库副本）：库中既存 52 张表全部可读；
增量同步新建 **168 张表**、补充 **8 个列**（`DH_WmsOrder.*`）；同步前后 52 张表行数**完全一致**（数据零破坏）；
模型 **176/176** 张表就位；自增主键与字符串主键两条 CRUD 往返均通过；
反向工程读回 220 张表，模型 176 张表全部覆盖。

### 反向工程与实体缓存

**反向工程**（对应 C# 的 `DAL.GetTables`）：数据库结构 → `EntityModel`，可写出 `Model.xml`，
再由 `codegen` 生成实体，形成“库 → 模型 → 实体”闭环：

```rust
let dal = Dal::open("Data Source=..\\Data\\DG.db;Provider=SQLite")?;
let model = dal.read_model()?;      // 读取全部表/列/主键/自增/可空/默认值
std::fs::write("Model.xml", model.to_xml())?;
```

```powershell
# 命令行用法（rcodegen）
rcodegen --conn "Data Source=..\Data\DG.db;Provider=SQLite" --list          # 列出库表
rcodegen --conn "Data Source=..\Data\DG.db;Provider=SQLite" --out Model.xml # 生成 Model.xml
```

- 当前支持 SQLite（`pragma_table_info` 表值函数 + `sqlite_master`，自增按 `AUTOINCREMENT` 识别）；
  其它数据库返回可操作提示，可按需扩展
- 实测：对历史库副本（220 表）一键反向生成 250KB `Model.xml`，产物可直接作为 `rcodegen --model` 的输入；
  固件模型“建库 → 反向 → 逐表逐列对比”roundtrip 全等（类型/主键/自增/可空/字符串长度）

**实体缓存**（对应 C# 的 `Meta.Cache` / `Meta.SingleCache`）：

```rust
let cache = dal.entity_cache("JiLiYu")?;                 // 整表缓存（读多写少）
let rows  = cache.entities(&dal, session.as_mut())?;     // 首次加载整表，之后走内存
let one   = cache.find_by_pk("Id", &1.into());

let single = dal.single_cache("VerifyCode")?;            // 单对象缓存（按主键点查）
let item   = single.get(&dal, session.as_mut(), &["k-001".into()])?;
```

- 默认过期 60 秒；任何写入（表句柄/实体层）都会**立即失效**对应表缓存，下次访问自动重载
- 与 C# 版的差异：C# 过期后“返回旧数据 + 异步更新”，Rust 版首版为“过期后同步重载”（语义更直观）

### MySQL 使用与集成测试

连接串与 XCode 完全兼容（键名：`Server`/`Port`/`Database`/`Uid`/`Pwd`/`SslMode`/`Charset`/`Timeout`），
驱动基于纯 Rust 的 `mysql` crate：

```rust
let dal = Dal::open_with_model(
    "Server=10.0.0.8;Port=3306;Database=mes;Uid=app;Pwd=***;provider=mysql;SslMode=None", model)?;
dal.sync_schema()?;   // 增量建表/补列（information_schema 探测）
```

- TLS（native-tls）：`SslMode=None/Disabled` 明文；`Preferred`（缺省）先试 TLS、服务器不支持时回退明文；`Required` 强制加密（不校验证书）；`VerifyCA`/`VerifyFull` 逐级校验；根证书用 `SslCa`/`CertificateFile`；客户端证书（`SslCert`/`SslKey`，PEM）暂不支持（会明确报错）
- MySQL 方言对齐 DH.NCode：布尔 `TINYINT`、字段说明生成列 `COMMENT`、`DECIMAL` 的 Length 覆盖 Precision
- 真实库端到端测试（默认自动跳过；只操作 `rcode_test_` / `rcode_live_` 前缀的专用表，结束即清理）：

```powershell
$env:RCODE_MYSQL = "Server=127.0.0.1;Port=3306;Database=rcode_test;Uid=root;Pwd=root;provider=mysql;SslMode=None"
cargo test --test mysql_e2e
```

#### 本机绿色版实例（一条命令拉起，无需安装）

```powershell
scripts\mysql-test-env.ps1 start     # 首次自动下载 MySQL 8.0.28 绿色包并初始化（约 212 MB）
scripts\mysql-test-env.ps1 status    # 端口 / 版本 / 连接串
scripts\mysql-test-env.ps1 stop      # 优雅关闭（用 mysqladmin shutdown）
scripts\mysql-test-env.ps1 clean     # 停并删数据目录；-PurgeDist 连程序缓存一起删
```

- 程序解压在全局缓存（`$env:RCODE_MYSQL_DIST` → `E:\Soft\mysql-dist`），**多仓库共享一份**；
  数据目录在 `target\mysql-test`（不入库，可随时重建）；端口 **3399**、`root/root123`、库 `rcode_test`
- 镜像实测：阿里云 ≈1.58 MB/s 可用（目前只有到 `MySQL-8.0`）；官方 `dev.mysql.com` 404/技术故障页，
  清华/中科大/华为云/腾讯云均无 8.4+ 的 `winx64`；要换版本把 zip 放进缓存目录用 `-ZipName` 指定即可
- 同时保留 MariaDB 分支（`-Vendor MariaDB`）：**MySQL 8.0.19+ 用 `AS _new` 行别名，MariaDB 只能用 `VALUES(col)`**，
  两条 `upsert_batch_by_unique` 语法分支都要在真实实例上各跑一遍
- 真机能力回归：`cargo test --test mysql_features_live`（JSON 列建表/读写、版本探测、行别名 Upsert）

### PostgreSQL / SQL Server / Oracle 使用与集成测试

三个驱动的连接串同样与 XCode 兼容，按 `provider` 分发（`highgo`/`kingbase`/`vastbase` 自动走 PostgreSQL 驱动）：

```rust
// PostgreSQL（也用于瀚高/金仓/海量）
let dal = Dal::open_with_model(
    "Server=10.0.0.9;Port=5432;Database=mes;Uid=app;Pwd=***;provider=postgresql", model)?;
// SQL Server（缺省 Encrypt=Required + TrustServerCertificate=true，可直连自签证书实例）
let dal = Dal::open_with_model(
    "Server=10.0.0.5;Port=1433;Database=mes;Uid=sa;Pwd=***;provider=sqlserver;Encrypt=false", model)?;
// Oracle（EZConnect 或 TNS 别名；需 Instant Client）
let dal = Dal::open_with_model(
    "Server=10.0.0.6;Port=1521;ServiceName=xepdb1;Uid=dbuser;Pwd=***;provider=oracle", model)?;
```

- VastBase（海量）：`provider=vastbase`（驱动组件 `dbserver-vastbase`）。连接串支持 `Search Path`/`SearchPath`/`Current Schema`（经连接参数下发，`current_schema()` 与表结构探测跟随该 schema）；建库语句为 `Create Database "x"`（内核不支持 `IF NOT EXISTS`/`ENCODING`，对齐 C# `VastBaseMetaData`）
- 自增回写：PostgreSQL 用 `INSERT ... RETURNING`（对齐 DH.NCode 的 `RETURNING *`）；SQL Server 用 `SCOPE_IDENTITY()`；
  Oracle 用序列 `SEQ_{表名}`（建表/同步结构时自动创建，插入时写 `NEXTVAL`、随后读 `CURRVAL`）
- 事务：PostgreSQL/MySQL/SQL Server 显式 `BEGIN`；Oracle 隐式事务（`begin()` 为空操作）；
  **`network` 也支持真事务**（`Db/Begin` → `Db/Commit`/`Db/Rollback`，服务端把语句固定到同一条会话，
  因此事务内可读自己的写、可拿未提交的自增值；远端是 C# `DbServer` 时自动降级为“不支持”）
- 真实库端到端测试（各库默认自动跳过；只创建/删除 `rcode_test_` 前缀的专用对象）：

```powershell
$env:RCODE_POSTGRES = "Server=127.0.0.1;Port=5432;Database=rcode_test;Uid=postgres;Pwd=***;provider=postgresql"
$env:RCODE_MSSQL    = "Server=127.0.0.1;Port=1433;Database=rcode_test;Uid=sa;Pwd=***;provider=sqlserver;Encrypt=false"
$env:RCODE_ORACLE   = "Server=127.0.0.1;Port=1521;ServiceName=xepdb1;Uid=rcode;Pwd=***;provider=oracle"
cargo test --test remote_e2e
```

> TLS：MySQL/PostgreSQL 已内置 native-tls（缺省 Preferred/Prefer：能 TLS 就 TLS、服务器不支持回退明文；`Require/VerifyCA/VerifyFull` 强制校验，根证书分别用 `SslCa`/`Root Certificate`）；Oracle 支持 `Protocol=tcps`（TLS 由 OCI 客户端/钱包管理）；SQL Server 可自选 `Encrypt`，默认加密+信任自签证书。
> TLS 后端可切换：`--no-default-features --features tls-rustls` 换用 rustls（**PEM 客户端证书**：MySQL `SslCert`/`SslKey`、PostgreSQL `SSL Certificate`/`SSL Key`；该后端下 `VerifyCA` 与 `VerifyFull` 均校验证书链与主机名，且与 `tls-native` 特性互斥）。
> 依赖镜像：工程内 `.cargo/config.toml` 已配置 rsproxy。

### 其它数据库（DH.NCode 全量驱动）

DH.NCode 内置的其余数据库均已接入，按 `provider` 分发：

| provider | 连接串要点 | 说明 |
|----------|------------|------|
| `duckdb` | `Data Source=mes.duckdb`（或 `:memory:`） | 内嵌引擎（`--features duckdb`，需 CMake）；自增=序列+`RETURNING` |
| `clickhouse` | `Server=..;Port=8123;Database=..` | HTTP 接口（`TSVWithNamesAndTypes`）；无事务；`UPDATE/DELETE` 走 `ALTER TABLE ... UPDATE` 语义仍受服务端限制 |
| `tdengine` | `Server=..;Port=6041;Database=..` | REST 接口；无事务 |
| `influxdb` | `Server=..;Port=8086;Database=..`（1.x） | 写入自动生成行协议；查询走 InfluxQL；不支持 UPDATE |
| `hana` | `Server=..;Port=30015;Uid=..;Pwd=..` | hdbconnect 原生协议（`hdb://`） |
| `firebird` | `Server=（缺省则内嵌）;Database=xx.fdb;Uid=SYSDBA;Pwd=..` | 运行时动态加载 `fbclient.dll`（可用 `FBCLIENT_LIB_DIR` 指定） |
| `db2` / `dameng` / `iris` / `access` | `Driver={...};...` 直通 ODBC；或 XCode 风格模板（缺省巴适） | 经 odbc-api 桥接本机 ODBC 驱动 |
| `mongodb` | `Server=..;Port=27017;Database=..`（或 `Uri=mongodb://...`） | SQL 子集翻译为文档操作；无 DDL（`sync_schema` 自动跳过） |
| `nova` | 同 MySQL | NovaDb 走 MySQL 协议（声明为 MySql 驱动） |
| `network` | `Server=http://..;Database=连接名;Password=令牌` | SQL 转发到远端 XCode DbServer（C# `DbServer` 或本仓 `examples/dbserver`）；打开即登录探明远端类型（占位符/分页按远端方言）；**事务已支持**（`Db/Begin`→`Db/Commit`/`Db/Rollback`，服务端固定一条会话；C# 服务端无此路由时自动降级为“不支持”）；无本地结构迁移 |
| `sqlce` | — | 明确不支持（SSCE 已停止维护） |

- 这些库的方言（类型/DDL/分页/自增/引用）与连接串解析均已有单测；网络型驱动另单测覆盖值转换与语句翻译
- DuckDB 使用提示：① `:memory:` 内存库为“每连接独立”，多连接流程（先 `sync_schema` 再 `open_session`）请用**文件库**；
  ② 文件库同一文件不允许并存两个连接（含同进程），操作需串行（与 SQLite 的多进程并发方案不同）
- DuckDB 因内嵌无需外部实例，直接在每台机器跑 `cargo test --features duckdb` 即可（含内嵌引擎全链路用例）
- 其余网络库的端到端用例在本机有实例时可按环境变量门控启用（见 `tests/remote_e2e.rs`）
- **`network`** 端到端（Rust ↔ Rust 或 C# ↕ Rust）：先 `cargo run --example dbserver -- "Data Source=demo.db;Provider=SQLite" 3305 tk123`，
  再设 `RCODE_NETWORK="Server=http://127.0.0.1:3305;Database=Demo;Password=tk123;provider=network"` 跑 `cargo test --test remote_e2e network`；
  服务端也可换成 C# `DbServer`（`Service.Tokens["tk123"] = ["Demo"]`）

### 实体生成工具（对应 C# 的 `xcode` 命令）

```powershell
# 1) 先看模型里有哪些表
cargo run --bin rcodegen -- --model <你的项目>\Entity\Model.xml --list

# 2) 生成全部表的实体到指定目录（默认取模型 Output 配置，否则 ./entities）
cargo run --bin rcodegen -- --model <你的项目>\Entity\Model.xml --out src\entities

# 3) 只生成指定表；--dry-run 预览不写盘；--force 覆盖非本工具生成的文件
cargo run --bin rcodegen -- --model <你的项目>\Entity\Model.xml --out src\entities --table JiLiYu,VerifyCode
```

生成的每个表一个文件（如 `ji_li_yu.rs`），带“自动生成”标记：

- 默认**只覆盖带标记的文件**，手写代码不会被误删（需 `--force` 才能覆盖其它文件）
- 内容不变的不会重写（重复执行无副作用，适合进 CI）

#### 双文件模式：实体 + 业务扩展（对应 DH.NCode 的 `{Entity}.cs` + `{Entity}.Biz.cs`）

`--kind entity,biz` 会为每张表生成两个文件：

| 文件 | 覆盖策略 | 对应 C# |
|------|---------|---------|
| `ji_li_yu.rs` | 生成器**全量覆盖**（带标记保护） | `JiLiYu.cs` |
| `ji_li_yu_biz.rs` | **永不覆盖**；已存在时只做“分析合并” | `JiLiYu.Biz.cs` |

业务扩展文件以 `// #region 名称` / `// #endregion` 划分区块（rust-analyzer 可折叠），重新生成时（与 DH.NCode 的 `EntityBuilder.Merge` 同语义）：

- 已存在的区块：**终不修改**，全部手写内容保留
- 骨架中新增而旧文件缺失的区块：自动补回（支持未来骨架升级）
- 无缺失区块时不写盘（幂等，适合进 CI）

```powershell
# 首次生成实体 + 业务扩展
cargo run --bin rcodegen -- --model <你的项目>\Entity\Model.xml --out src\entities --kind entity,biz

# 之后只刷新业务扩展（补齐缺失区块，不动手写内容）
cargo run --bin rcodegen -- --model <你的项目>\Entity\Model.xml --out src\entities --kind biz
```

### 对象实体用法（与 C# 侧 Entity 一致）

生成文件自带 `Entity` 实现（对象化增删改查），用法与 C# 的 `entity.Save()` 对应。

生成的实体**字段私有**，通过 `列名()` 读取、`set_列名()` 写入；写入会自动记录脏数据
（值未变化不登记），因此 `update`/`save` **只写变化列**，没有任何修改时**不发 SQL**
（对齐 DH.NCode `EntityPersistence.Update` 的 `if (!entity.HasDirty) return 0;` 与脏列 `SET`）：

```rust
let mut order = Order::new();              // 等价 C# 的 new Order()
order.set_code(Some("HLT-001".into()));    // 写入并记录脏列 Code
order.insert(&dal, session.as_mut())?;     // 插入并回写自增主键；成功后清空脏数据
order.set_amount("12.34".parse()?);        // 只登记 Amount
order.save(&dal, session.as_mut())?;       // UPDATE 只含 Amount（+ 审计列）
order.save(&dal, session.as_mut())?;       // 无修改：直接返回 0，不发 SQL

let one  = Order::find(&dal, session.as_mut(), &[(*order.id()).into()])?; // 按主键查（FindByID）
let list = Order::query(&dal, session.as_mut(),
    &Query::new().filter(Where::new().like("Code", "HLT%")).page(1, 20))?; // 条件 + 分页
let n    = Order::count(&dal, session.as_mut(), None)?;
order.delete(&dal, session.as_mut())?;
```

> 生成的接口文件只定义访问器契约（`I{Name}`）；日常直接调用实体上的同名访问器即可，无需 `use` trait。
> 手写实体与 `#[derive(Entity)]` 实体保持原有 `pub` 字段与"写全部非主键列"的行为（向后兼容），
> 需要同样的优化时实现 `Entity::dirty_state()` 返回自己的 `DirtyState` 即可。

#### 写入最小化的覆盖范围（哪些 API 只写变化列）

| 方法 | 写入列 |
|---|---|
| `insert` / `insert_batch*` / `insert_ignore_batch` / `replace_batch` | 全列（插入语义） |
| `save` / `save_batch` / `save_batch_sharded` | 已存在 → **只写脏列**（无脏 0 SQL）；新增 → 批量插入 |
| `update` / `update_batch` / `update_sharded` / `update_batch_sharded` | **只写脏列**；无脏返回 0 |
| `update_columns(dal, session, &["Amount"])` | **只写指定列**（显式列集；成功后只清这些列的脏） |
| `enqueue_save` + `EntityQueue::flush`（`SaveAsync` 等价） | 行已存在 → **只写脏列**；行不存在 → 插入全列；无脏不入队 |
| `upsert_batch` / `upsert_batch_sharded` | SQL 级整行覆盖（`ON CONFLICT DO UPDATE` 全列**除创建审计列**：`CreateTime`/`CreateUser`/`CreateUserID` 只写一次）；需要最小写入请用 `save_batch*` |
| `TableRef::upsert_batch_by_unique` | 按**业务唯一键**一条语句多行 Upsert；`increment_columns` 指定的列冲突时**累加**（`列=列+excluded.列`），适合计数/统计表 |
| `SharedStore::with_write_session` | 一批写操作自动包事务（回调成功才提交，失败自动回滚）；SQLite/DuckDB 走串行、MySQL/PG 走并发会话 |
| `Dal::detect_server` / `server_info` / `sql_features` | **打开连接时探测一次服务端版本并缓存**（`SELECT VERSION()`）；SQL 生成据此分流：MySQL 8.0.19+ 用 Upsert 行别名（`VALUES()` 自 8.0.20 废弃）、MariaDB 继续 `VALUES()` |

> **防呆约定**：启用脏追踪的实体（生成实体，或手写实现 `dirty_state()`）必须通过会登记脏数据的 setter 修改字段；
> 直接改 `pub` 字段不会标脏，`update` 会认为"没有变化"而返回 0。生成实体字段私有，编译期即可杜绝该误用。

#### 写入/装载性能要点

- 更新按脏列取值（`Entity::column_value`，生成实体按列名直接取）——宽表只克隆变化列，不再全字段收集；
- 单行 `insert` / `update` 使用 **owned 列集合**（值直接移入 SQL 参数），热路径少一次全列克隆；
- `save_batch` 对“无自增列 + 单一主键”一次 `IN` 查询判定存在性（N 次点查 → 1 次）；
  `save_batch_sharded` 按 `(连接, 物理表)` 分组后每组一次 `IN`（跨库自动路由）；
- `RowSet` 的列名索引**同结果集只构建一次**（各行共享），多列/多行装载不再 O(列数²)；
- 实体缓存默认 **`Blocking`**（过期即同步重载，强一致安全）；读多写少、可容忍短暂旧值的表可
  `cache.set_consistency(pek_rcode::cache::CacheConsistency::StaleWhileRevalidate { max_stale })`（过期后在窗口内先返回旧值、下次访问刷新）；
- 无脏数据时 `update` / `save` / `update_columns` 不发 SQL、`enqueue_save` 不入队。

> **缓存选型建议**：权限/余额/库存等强一致数据 → 用 `Blocking`，或直接 `find`/`find_by_pk` 查库（不经整表缓存）；
> 参数/字典/分类等读多写少 → 可开 `StaleWhileRevalidate`；跨进程写入的实时性任何进程内缓存都无法保证，用短过期或直查。
>
> **数据库压力**：整表缓存每表**每 60s 至多一次** `SELECT *`（仅在有访问时触发），且**并发过期单飞**
> （写锁内只查一次，其它线程等待复用结果）；≤1000 行的小表可忽略，万行以上或写频繁的表不建议用整表缓存
> （写后失效会让每次读都整表重载）。

> 生成产物已用真实模型（`JiLiYu`、`VerifyCode`）做过编译与运行验证。

### 分表（与 DH.NCode 共用同一批分表）

对应 DH.NCode 的 `Shards/TimeShardPolicy`：按时间把同一实体的数据落到不同物理表（`WmsLog` → `WmsLog_202609`），
**表名 / 连接名生成规则与 C# 完全一致**（`TablePolicy` / `ConnPolicy` 模板 + .NET 日期格式子集），
两边可直接共用同一批数据库表。模型列标注 `DataScale="timeShard:表模板[:连接模板]"` 后，`rcodegen` 会生成 `shard_policy()`。

#### 透明分表（表级 API 自动路由，对齐 C# `Meta.ShardPolicy`）

模型里声明 `DataScale="timeShard:..."` 后，**表级 CRUD 无需显式调用 `*_sharded`**：

```rust
let table = dal.table("WmsLog")?;          // 模型里 CreateTime 有 DataScale="timeShard:yyyyMMdd"

// 写入：按 CreateTime 路由到 WmsLog_20260927（不存在时自动建表）
table.insert(session.as_mut(), &[("CreateTime", time.into()), ("Note", "x".into())])?;

// 查询/计数/条件删除：按 Where 中的时间区间跨分表
let filter = Where::new().ge("CreateTime", start).lt("CreateTime", end);
let rows = table.query(session.as_mut(), &Query::new().filter(filter.clone()))?;
let n = table.count(session.as_mut(), Some(&filter))?;
let deleted = table.delete_where(session.as_mut(), &filter)?;

// 批量写入：按分表字段逐行分组（对齐 C# BatchInsert 分表分支）
table.insert_batch(session.as_mut(), &rows, None)?;

// 按主键：雪花 Id 主键表可按主键解析时间自动路由
table.update_by_pk(session.as_mut(), &[("Note", "y".into())], &[id.into()])?;
table.delete_by_pk(session.as_mut(), &[id.into()])?;
```

规则（与 C# 逐条对齐）：

| 场景 | 行为 |
|---|---|
| 无条件查询 / 条件里没有分表字段 | 查**模型默认表**（C# `where == null` 同样不走分表） |
| 目标分表不存在 | 写入自动建表（受迁移档位约束）；更新/删除返回 0 |
| 目标分表**已存在**但缺列（模型新增列后的旧分表） | `ensure_shard_table` 按模型补齐缺失列 / 对齐索引（本进程首次见到该分表时做一次，之后内存缓存跳过）——按天分表不在模型表里，`sync_schema` 不会碰它们 |
| 显式物理表 `dal.table_as(name, "X_20260927")` | **永不自动分表**（分表引擎内部依赖此机制防递归） |
| 分表字段是雪花 `Int64` 主键 | 按雪花解析时间路由（`update_by_pk`/`delete_by_pk` 也可用） |

#### 显式分表 API（需要自选分片/区间遍历时）

```rust
let policy = WmsLog::shard_policy();
// 或手工构造：
// 时间列：TimeShardPolicy::new("CreateTime").with_table_policy("{0}_{1:yyyyMMdd}")
// 雪花Id：TimeShardPolicy::new("Id").with_table_policy("{0}_{1:yyyy}").with_snow(pek_rcode::snowflake::shared())

let mut log = WmsLog::new();
log.set_create_time(chrono::Local::now().naive_local());
log.insert_sharded(&dal, session.as_mut(), &policy)?;          // 路由到 WmsLog_20260927（不存在时自动建表）
log.update_sharded(&dal, session.as_mut(), &policy)?;
log.delete_sharded(&dal, session.as_mut(), &policy)?;
let one = WmsLog::find_sharded(&dal, session.as_mut(), &policy,
    &log.create_time().clone().into(), &[(*log.id()).into()])?; // 不存在的分表直接返回 None

// 跨表查询：条件能推导出分表字段区间时自动展开多表；分页跨表续页（与 C# FindAll 分表分支同语义）
let filter = Where::new().ge("CreateTime", start).lt("CreateTime", end);
let list = WmsLog::query_sharded(&dal, session.as_mut(), &policy,
    &Query::new().filter(filter.clone()).order_by("CreateTime", false).page(1, 20))?;
let n = WmsLog::count_sharded(&dal, session.as_mut(), &policy, Some(&filter))?;
let removed = WmsLog::delete_where_sharded(&dal, session.as_mut(), &policy, &filter)?;

// 区间遍历（对应 Meta.AutoShard；只走已存在的分表，start > end 时倒序）
let counts = dal.table("WmsLog")?.auto_shard(&policy, start, end, |t, s| t.count(s, None))?;

// 删除区间分表（对应 C# 生成代码的 DropWith；只删已存在的分表，基础表不受影响）
let dropped = dal.table("WmsLog")?.drop_shards(&policy, start, end)?;

// 自动分库（连接级分片 ConnPolicy，对应 C# DAL.Create 的连接解析）：
// 已注册的连接名路由到注册的 Dal（对应 DAL.AddConnStr；名称大小写不敏感）；
// 未注册的连接名按 C# 规则自动落为 {数据目录}/{连接名}.db（默认 {程序目录}/Data）
let other = std::sync::Arc::new(Dal::open_with_model(conn_2027, model_2027)?);
pek_rcode::shards::register_connection("DH_2027", other)?;
let db_policy = TimeShardPolicy::new("CreateTime")
    .with_conn_policy("{0}_{1:yyyy}")           // 连接名 DH_2027
    .with_table_policy("{0}_{1:yyyyMMdd}");
log.insert_sharded(&dal, session.as_mut(), &db_policy)?;   // 自动写进 DH_2027 库的分表
let list = WmsLog::query_sharded(&dal, session.as_mut(), &db_policy, &query)?;  // 跨库自动合并

// 批量写入（对应 C# EntityExtension / IDbSession 批量族）：整批多行 VALUES；分表自动分组、跨库自动路由
let mut batch = vec![/* WmsLog ... */];
let n = WmsLog::insert_batch(&dal, session.as_mut(), &batch, None)?;                     // 普通表
let n = WmsLog::insert_batch_sharded(&dal, session.as_mut(), &db_policy, &mut batch, None)?; // 分表/分库
let n = WmsLog::upsert_batch(&dal, session.as_mut(), &batch, None)?;                     // 按主键插入或更新
let n = WmsLog::upsert_batch_sharded(&dal, session.as_mut(), &db_policy, &mut batch, None)?; // 分表 Upsert
let n = WmsLog::insert_ignore_batch(&dal, session.as_mut(), &batch, None)?;              // 忽略重复（SQLite/MySQL/PG）
let n = WmsLog::replace_batch(&dal, session.as_mut(), &batch, None)?;                    // 整行替换（SQLite/MySQL）
let n = WmsLog::update_batch(&dal, session.as_mut(), &batch)?;                           // 逐条按主键更新
let n = WmsLog::update_batch_sharded(&dal, session.as_mut(), &db_policy, &batch)?;       // 分表逐条更新
let removed = WmsLog::delete_batch(&dal, session.as_mut(), &batch, None)?;               // 主键 IN 分批
```

- 表句柄层同样可用：`dal.table_as("WmsLog", "WmsLog_202609")` 以物理表名操作（列元数据仍取模型），
  以及 `TableRef::query_sharded` / `count_sharded` / `delete_sharded` / `auto_shard`、`Where` 条件推导 `shards_of` / `shards_of_trim`；
- 分表**写操作自动建表**（结构照抄模型含索引；`Migration=Off` / 只读档不建——对齐 C# `EntitySession.CheckTable`）；读操作跳过不存在的分表；
- 雪花 Id 分表：`insert_sharded` 在 Id 为空时自动生成并回写实体（对应 `AutoFillSnowIdPrimaryKey`）；
  `snowflake::Snowflake` 与 C# 位级互通，`id_at(t)`（对应 C# `GetId`）可用于构建 Id 区间条件；
- **自动分库（连接级分片 `ConnPolicy`）**：按连接名解析目标 `Dal`（对齐 C# `DAL.Create`）——
  已注册连接（`shards::register_connection`，对应 `DAL.AddConnStr`，大小写不敏感）路由到注册的库；
  未注册的连接名按 C# 规则**自动落为 SQLite 库** `{数据目录}/{连接名}.db`（默认 `{程序目录}/Data`，
  可用 `shards::set_auto_db_dir` 覆盖）；跨库查询 / 计数 / 条件删除 / 遍历 / 删表与实体增删改查全自动切换会话；
- **批量写入（对应 C# `EntityExtension` / `IDbSession` 批量族，全清单）**：
  - `insert_batch`（普通表多行 `VALUES`）、`insert_batch_sharded`（**提前计算分片 → 按（连接, 物理表）分组 → 分组批量插入**：跨库自动路由、
    雪花主键逐行生成并回写；首行自增列为 0 时整批排除自增列、**不回写自增主键**——与 C# 一致）；
  - `insert_ignore_batch`（`Insert Or Ignore` / `Insert Ignore` / `On Conflict Do Nothing`）、
    `replace_batch`（`Insert Or Replace` / `Replace Into`）、
    `upsert_batch` / `upsert_batch_sharded`（`On Conflict(pk) Do Update` / `On Duplicate Key Update`；
    更新列排除主键与自增列；存在自增列时拒绝"部分指定主键"混合批——对齐 C# `Save(list)`）；
    不支持多行实现的方言：InsertIgnore/Replace 报错（与 C# 一致），Upsert 回退逐行查主键后更新/插入；
  - `update_batch` / `update_batch_sharded`（逐条按主键更新——对齐 C# `BatchUpdate` 的无可选批更新方言行为）；
  - `save_batch` / `save_batch_sharded`（对应 `Save(list)`：逐实体按 `save` 规则拆分，
    **新增合并批插、已存在逐条更新**；分表版自动路由）；
  - `delete_batch` / `delete_batch_sharded`（单一主键 `IN` 分批 1000）；**分批删除** `TableRef::delete_where_batched`
    （对应 C# `EntityPersistence.Delete(where, maximumRows)`：默认每批 10000、批间 100ms，
    MySQL/SQL Server/PostgreSQL/Oracle/SQLite 生成 `LIMIT` / `TOP` / `ctid` / `ROWID` / `rowid` 批删除语句，
    其余方言回退一次性删除；`max_rows` 可截断）；
  - **批量导航装载** `Navigation::load_ones` / `load_manys`（一次 `IN` 查询按值分组，
    对应 C# LINQ `BatchLoadNavigations`，消除 HasOne/HasMany 的 N+1）；
  - `batch_size` 默认 5000（对齐 C# `DAL.GetBatchSize()`）；实体队列 `EntityQueue::flush` 的连续 Insert/Delete 段亦自动合并批量；
  - **脏字段更新**：`rcodegen` 生成的实体字段私有，`set_列名()` 写入时比较新旧值并登记脏列；
    `update`/`save` 只把脏列拼入 `SET`，脏数据为空时直接返回 0（不发 SQL），写入成功后清空脏数据
    （对齐 C# `Dirtys` / `UpdateColumns` 列级跟踪）；批量写入（`insert_batch`/`upsert_batch` 等）成功后同样清空脏数据；
  - 有意不做（机制边界）：C# 的 `Transform` 抽取器（树状/递归实体显式化，Rust 侧用普通查询组装）、
    Oracle/MySQL 参数数组式批量 Update（逐条回退等价）；手写/`derive` 实体默认仍写全部非主键列（向后兼容）；
- **`SaveAsync` 等价物**：`Entity::enqueue_save` 入队（新增 → 插入段合并批插；其余 → Upsert）
  + `EntityQueue::flush`（达到批大小自动 flush）；定时/延迟由调用方驱动（`dhrust::threading::Timer`
  或异步任务），Task 版异步可用 `async_dal::AsyncDal::with_session` 包裹任意同步实体操作；
- `BETWEEN` 条件按 SQL 闭区间处理（右端 +1 秒参与扫描，只会多扫、不会漏）。

### 资源占用与海量数据边界（高并发 / 物联网场景）

框架自身的开销是**确定且很小**的，真正的瓶颈在"用错了模式"（把大表整表缓存、每消息建长事务等）。

**线程**：脏追踪、实体缓存、批量写入、`EntityQueue` 全都**不创建线程**。
缓存过期刷新在调用方线程内完成（单飞：并发过期只有一个线程查库，其余线程等它完成后复用），
`EntityQueue` 没有内置定时器——flush 时机由调用方决定。进程线程数只由业务的并发模型与连接池决定。

**每实体固定内存**：`DirtyState` = 32 字节（`Option<DirtyState>` = 40）；脏列名用 `&'static str` 保存，
代码生成的实体登记脏列**不产生堆分配**；脏项向量在 `clear` 后保留容量复用，不反复分配。

**缓存**：命中时返回 `Arc<Vec<DbRow>>` 快照（只增引用计数，不复制整表），多线程共享同一份数据；
`EntityCache` 自身 88 字节。

微基准（`cargo test --release --test perf_guard -- --ignored --nocapture --test-threads=1`，本机实测）：

| 场景 | 优化前 | 优化后 | 说明 |
|------|--------|--------|------|
| 单列脏登记 + 清空 | 65.3 ns / **1 次分配** | **35.6 ns / 0 次分配** | 生成实体走 `mark_static` |
| 典型保存周期（5 列登记 + 取列 + 清空） | 520.0 ns / **12 次分配** | **137.6 ns / 0 次分配** | `with_columns` 持锁遍历，不再为列名建字符串 |
| 缓存元数据读（过期时间 + 模式 + 有效性） | 38.7 ns（2 次 Mutex + RwLock） | **13.0 ns** | 元数据改原子变量，只剩一次读锁 |
| 同上，8 线程并发 | 208.1 ns（锁争用 5.4×） | **44.9 ns** | 争用基本消失 |

**海量设备/高并发下的推荐做法**：

1. **整表缓存只用于配置类小表**（DH.NCode 同样建议 ≤1000 行）。设备表、消息表、日志表**不要**开
   `EntityCache`——一次 `SELECT *` 会把整表拉进内存，且写后失效会导致每次读都重载。
2. **实体即用即弃**：每处理一条消息就构造/装载实体、保存后丢弃；不要常驻百万实体对象
   （每实体 32 字节 + 脏项堆，100 万常驻 ≈ 数十 MB，且 GC 不参与）。
3. **写路径按量选型**：`insert_batch` / `upsert_batch` / `save_batch`（默认 5000 行一批）
   显著优于逐条 `save`；`enqueue_save` 会为每条记录构造**完整字段集**（非零拷贝），
   超高吞吐时直接用批量 API。
4. **只写变化列**（默认行为）→ 减少 WAL / redo / binlog 与主从复制流量，这是对数据库压力最直接的削减。
5. **一个实体不要跨线程共享**：`DirtyState` 是互斥锁，跨线程共享同一实体会产生锁争用；
   让每条消息的处理线程拥有自己的实体。
6. **会话按线程使用**：从池里 `checkout` 的 `session` 不要跨线程传递；池默认 `Max=1000`、空闲 30s 回收，
   并发写线程数远小于此值时可按实际并发调小，避免数据库侧连接数压力。
7. **避免长事务**：事务会阻塞读写分离切换、延长行锁持有时间；一次消息处理一个短事务或直接自动提交。

### 读写分离与只读连接（对应 DH.NCode `DAL.Reads` / `DbBase.Readonly`）

**连接名约定与 C# 完全一致**（`DAL.cs`）：主连接 `X` 对应 `X.readonly`（单副本）
或 `X.readonly.rd0` / `.rd1` / …（多副本，轮询）。

```rust
// 1) 启动时从 Config/Database.toml 自动发现并挂载副本
let file = pek_rcode::database::DatabaseFile::load(&base)?;
let replicas = Dal::read_replicas_from_file(&file, &base, "main")?;
dal.attach_read_replicas(replicas);

// 2) 只读查询（轮询副本；未配置副本时自动回退主库）
let mut s = dal.read_session()?;
let list = Order::query(&dal, s.as_mut(), &query)?;

// 3) 按表策略：写入后要求立刻读到最新值的表强制走主库
dal.set_ignore_tables(&["DH_Order"]);
let mut s = dal.read_session_for("DH_Order")?;

// 4) 主从延迟告警/对账期间：一键全切主库
dal.set_primary_only(true);
```

- **只读连接**：连接串 `Readonly=true`（对齐 `DbBase.Readonly`）——写语句与事务
  在**调用点直接报错**、不发 SQL；`Dal::set_readonly(bool)` 运行期切换（对齐 `SuspendReadOnly`）；
- 副本会话创建失败 → **自动回退主库**（可用性优先）；
- 与 C# 的差异：不提供 `IgnoreTimes`（时段判定依赖本地时区），用 `set_primary_only` 代替；
- **事务内一致性**：本库会话是显式取出的，`read_session` 返回独立会话；
  需要"同一事务内读写一致"时全部用 `open_session` 的同一会话。

### 仅插入表（`InsertOnly`，日志/记录/事件表）

`Model.xml` 里 `<Table Name="DhLog" InsertOnly="True">`，`rcodegen` 会为实体生成
`fn insert_only() -> bool { true }`：

- `update` / `delete`（含批量删除）**直接报错**——对齐 C#「只写的日志型数据禁止修改/禁止删除」；
- `save` / `save_batch` / `enqueue_save` **不查主键是否存在，直接插入**——
  对齐 C# `if (InsertOnly) batch.Insert(...) else batch.Save(...)`，**每行省一次存在性查询**；
- 解析→写出→再解析往返保留该属性（`InsertOnly="true"`）。

> 顺带澄清一个常见误解：DH.NCode 里"针对单表的只读"只有两种——
> `InsertOnly`（只插不改不删）与 `Migration="ReadOnly"`（结构迁移只生成 DDL 不执行）；
> 没有"表级只读数据"的开关，`FieldItem.ReadOnly` 只影响代码生成/界面，不影响 SQL 列数。
> 需要"整张表禁止写"请用**只读连接**。

### 小表自动走缓存（`MaxCacheCount`，对齐 C# 生成的 `FindByXxx`）

`Model.xml` 里 `<Table MaxCacheCount="1000">`（**默认 1000**；`0` = 禁用）：

- `rcodegen` 为每个**唯一索引**（列全部非空）生成 `find_by_xxx`，内部统一调用
  `Entity::find_cached_by`：
  - 表行数 < `MaxCacheCount` → **整表实体缓存内存匹配，零 SQL**；
  - 否则 → `WHERE ... LIMIT 1` 走库；
  - 字符串匹配忽略大小写（与 `COLLATE NOCASE` / C# `EqualIgnoreCase` 一致）。
- 行数取自 `Dal::cached_count`（**60 秒缓存**；SQLite 用 `MAX(自增列)`，其余 `COUNT(*)`；
  任何添删改立即失效）——对应 C# `EntitySession.Count`。
- **含 `DataScale="time"` / `timeShard` 列的表自动 `MaxCacheCount = 0`**（时序/大表不缓存），
  对齐 C# `EntityBuilder.Prepare`。

```rust
// 生成代码（唯一索引 Code）：
// pub fn find_by_code(dal: &Dal, session: &mut dyn SqlSession, code: String) -> Result<Option<Self>>
let user = DhUser::find_by_code(&dal, s.as_mut(), "U001".into())?;
```

### 视图表（`IsView`，禁增删改）

`<Table IsView="True">`（或实体名以 `#` 开头，对齐 C# `bt.IsView || bt.Name[0] == '#'`）：

- **所有写入（单行/批量/按主键/条件删除/分批删除）直接报错**「视图无法添删改！」，
  对齐 C# `EntitySession` 的 6 处 `if (DataTable.IsView) throw`；
- **结构迁移全部跳过**（不建表、不补列、不建分表），对齐 `CheckModel`/`InitData` 的视图分支；
- 查询照常（视图只读场景走 `read_session` 更合适）。

### 结构迁移档位（对应 DH.NCode 的 `Migration` 枚举）

`Dal::sync_schema()` 按档位执行结构迁移，语义与 DH.NCode 逐档对齐（默认 `On`）：

| 档位 | 行为（对应 C# `DbMetaData.CheckTable` 分支） |
|------|------|
| `Off` | 完全跳过（`SetTables` 直接返回） |
| `ReadOnly` | 只检查、不执行；将 DDL 收集到 `SchemaReport.pending_sql` 供人工执行 |
| `On`（默认） | 创建类：建表 / 补列 / 补索引；**外加字符串列长度放宽**（不缩窄、不改类型、不删除） |
| `Full` | 新建 + **修改**（列类型 / 长度任意方向）+ **删除**（多余列 / 多余索引）——删除类动作仅此档允许 |

> 长度放宽在 `On` 档即生效，是与 C# 的细节对齐：`CheckColumnsChange` 里
> `IsColumnLengthChanged`（仅“模型长度 > 库长度”的字符串列）传的是 `@readonly`，
> 而类型变化 `IsColumnTypeChanged` / 任意长度差异 `IsColumnChanged` / 删列才带 `onlyCreate`。
> 不支持 `ALTER COLUMN` 的库（SQLite/Firebird/Access）只记 `notes` 提示人工（C# 走重建表，
> 本库暂不自动重建以免动数据）。

配置来源（优先级从高到低）：

1. 连接串：`Data Source=demo.db;Provider=SQLite;Migration=Full`（对应 `DbBase` 从连接串解析）
2. 模型级：`<Option><Migration>ReadOnly</Migration></Option>`（对应 `XCodeSetting.Migration`）
3. 缺省 `On`

- **表级只能收紧、不能放大**：`<Table Name="DH_Order" Migration="Off">`，生效档 = `min(表级, 全局)`（与 `ResolveMigration` 一致）
- 运行时可用 `dal.set_migration(Migration::Full)` 覆盖；查询 `dal.migration()`
- 安全边界：模型外的多余表**从不自动删除**（与 XCode 相同）；单条删除/修改失败不中断整体，记入 `SchemaReport.notes` 提示人工处理
- 预检：`dal.diff_schema()` 只读比对，`alter_sql`（补齐类）与 `full_sql`（修改/删除类）可导出人工审阅

```rust
// Full 档：修改列类型 + 删除多余列/索引（先删索引再删列，顺序与 XCode 一致）
let dal = Dal::open_with_model("Data Source=demo.db;Provider=SQLite;Migration=Full", model)?;
let report = dal.sync_schema()?;
println!("{report}");   // 新建 0 张，补充列 0 个，…；改列：DH_Order.Amount；删列：DH_Order.Extra
```

---

## 三、Model.xml 兼容性（迁移的关键）

- **同一份文件双端共用**：Rust 直接解析 C# 项目现有的 `Model.xml`（`https://newlifex.com/Model202509.xsd` 命名空间），无需转换
- **语义对齐**（已按 DH.NCode 源码逐一核对）：
  - `Nullable` 缺省 `false` → 建表追加 `NOT NULL`（与 XCode 一致；审计列需显式赋值）
  - `TableName` 缺省等于 `Name`；`ColumnName` 缺省等于 `Name`
  - SQLite 自增必须为主键：`INTEGER PRIMARY KEY AUTOINCREMENT`
  - SQLite 字符串列生成 `COLLATE NOCASE`（与 XCode 保持一致，保证大小写不敏感检索）
  - **属性全保真**（2026-10-23）：表级 `ConnName`/`BaseType`/`IsView`/`InsertOnly`/`Migration`/`MaxCacheCount`，
    列级 `Category`/`ItemType`/`UsingCache`/`RawType`/`ShowIn`/`Map`/`Model`/`Type`/`DataScale`/`DefaultValue` 等
    全部解析并**原样写回**；未显式识别的属性（含 C# 里拼写错误的 `Lengt`）进 `extra` 保留，解析 → 写出 → 解析 **零丢失**
  - **索引保真**：`<Indexes>`/`<Index Columns Unique>` 全量保留，`sync_schema` 自动 `CREATE INDEX`
    （C# 权威模型 53 表共 162 个索引；`Device.Code` 等唯一索引直接影响百万设备按 Code 查询的性能）
  - 未知属性 / 未知元素一律忽略**且写回保留**，向后兼容新版本 XSD
- **可写出**：`EntityModel::to_xml()` 输出同规范 XML（解析 → 写出 → 解析 完全一致），可交回 C# 侧使用
- **已回归验证**：本仓库真实 `Model.xml`（176 表、3088 列、8 种数据类型）解析、建表、写出全部通过；
  **历史库副本共库验证**（2026-09-27）：52 张既存表增量同步零破坏（新建 168 表 / 补 8 列），176/176 表就位，CRUD 往返通过

### 多数据库类型映射（节选）

| DataType | SQLite | MySQL | SQL Server | PostgreSQL | Oracle |
|----------|--------|-------|------------|------------|--------|
| Int32 | `int`（自增为 `integer`） | `int` | `int` | `integer` | `number(10)` |
| Int64 | `integer` | `bigint` | `bigint` | `bigint` | `number(19)` |
| Decimal(18,4) | `decimal` | `decimal(18,4)` | `decimal(18,4)` | `numeric(18,4)` | `number(18,4)` |
| String(50) | `nvarchar(50)` | `varchar(50)` | `nvarchar(50)` | `varchar(50)` | `varchar2(50)` |
| String(不限) | `text` | `longtext` | `nvarchar(max)` | `text` | `clob` |
| Json | `text`（SQLite 无 JSON 类型，声明 `json` 会得 NUMERIC 亲和度） | `JSON` | `nvarchar(max)` | `jsonb` | `clob` |
| DateTime | `datetime` | `datetime` | `datetime` | `timestamp` | `timestamp` |
| Boolean | `bit` | `TINYINT` | `bit` | `boolean` | `number(1)` |

其余方言差异（分页 `LIMIT/OFFSET` vs `OFFSET..FETCH`、占位符 `?` / `@pN` / `$N` / `:pN`、
标识符引用 `` ` `` / `[]` / `""`、自增 `AUTO_INCREMENT` / `IDENTITY(1,1)` / `GENERATED BY DEFAULT AS IDENTITY`）
均由 `dialect` 统一处理，并有针对性单测。

`Json` 的值语义与 `String` 完全等价（`DbValue::Text`、实体字段 `String`），差别只在建表类型与反向工程识别：

- 反查时把 `json`/`jsonb` 列识别为 `Json`，否则 `sync_schema` 会把原生 JSON 列误判为 `longtext` 并降级；
- MySQL 的 JSON 列在协议层字符集是 `binary`（带 `BINARY_FLAG`），驱动必须按文本还原（否则读成 `Blob`）；
- PostgreSQL 的 `json`/`jsonb` 不在 `String` 的 `FromSql` 白名单里，按原始字节解码为文本（保留原文，不经 serde 重排序）；
- **MySQL 的 JSON 列不能直接建索引**（`ERROR 3152`），要用 `<Index Expression="...">` 声明函数索引 / 多值索引：

```xml
<Indexes>
  <!-- 多值索引：`WHERE 'a' MEMBER OF (Payload->'$.tags')` 可走索引（MySQL 8.0.17+） -->
  <Index Name="ix_doc_tags" Expression="CAST(Payload->'$.tags' AS CHAR(20) ARRAY)" />
  <!-- 函数索引（MySQL 8.0.13+）：按 JSON 标量等值/排序 -->
  <Index Name="ix_doc_count" Expression="CAST(Payload->'$.count' AS UNSIGNED)" />
</Indexes>
```

表达式索引的取舍：
- **必须显式 `Name`**：库里读不回表达式（`information_schema.STATISTICS.COLUMN_NAME` 为 `NULL`），
  只能按名字做幂等比对；缺 `Name` 在模型解析阶段直接报错；
- 各方言生成：MySQL `ON t ((expr))` 双层括号，PostgreSQL / SQLite / DuckDB / Oracle 单层；
  SQL Server 只能用计算列，`create_index_sql` 返回 `None`（不生成）；
- 反向工程保留表达式的**索引条目**（`columns` 为空），但读不到表达式本身 → 判定「多余」时**保守跳过**，
  `Migration=Full` 也不会误删这类索引；
- 坑：MySQL 8.0.28 上，若同一会话先读过 `information_schema`，再建函数/多值索引会误报
  `ERROR 3107 Generated column can refer only to generated columns defined prior to it`；
  `COM_RESET_CONNECTION` 无效，`Dal::exec_ddl` 会**换一条物理连接重试一次**。

---

## 四、安全与可靠性

- **全参数绑定**：查询与写入不拼接字面量；`Where` 支持 `In/Between/Like/IsNull` 等，空 `IN` 集合会降级为恒真/恒假而非非法 SQL
- **标识符转义**：表名/列名按方言引用（内部引号双写），阻断标识符注入
- **迁移只增量**：`sync_schema` 仅建表、补列与字符串长度放宽；缩窄/改类型/删列需 `Migration=Full`；补列时若为 `NOT NULL` 且无默认值会自动降级为可空，避免存量数据违约
- **与 C# 共存**：SQLite 打开时启用 WAL + 忙等待（5s），多进程读写与 C# 端互不阻塞

---

## 五、工程结构

```
Pek.RCode/
├── src/
│   ├── lib.rs        入口与概念对照（crate 文档）
│   ├── model.rs      Model.xml 解析 / 写出 / 子集
│   ├── types.rs      数据类型系统
│   ├── value.rs      值模型（DbValue）与时间文本（含 RFC3339 兼容）
│   ├── dialect.rs    多数据库方言（16 种库的类型/DDL/分页/自增/引用）
│   ├── session.rs    SqlSession 抽象与结果集
│   ├── sqlite.rs     SQLite 驱动
│   ├── mysql.rs      MySQL 驱动（XCode 连接串 / information_schema / LAST_INSERT_ID）
│   ├── mssql.rs      SQL Server 驱动（tiberius）
│   ├── postgres.rs   PostgreSQL 驱动（含 HighGo/金仓/VastBase）
│   ├── oracle.rs     Oracle 驱动（序列 SEQ_{表名}）
│   ├── duckdb.rs     DuckDB 驱动（内嵌，`--features duckdb`）
│   ├── clickhouse.rs ClickHouse 驱动（HTTP）
│   ├── tdengine.rs   TDengine 驱动（REST）
│   ├── influxdb.rs   InfluxDB 驱动（行协议 + InfluxQL）
│   ├── hana.rs       SAP HANA 驱动（hdbconnect）
│   ├── firebird.rs   Firebird 驱动（rsfbclient 动态加载）
│   ├── odbc.rs       ODBC 桥（DB2/达梦/IRIS/Access）
│   ├── mongodb.rs    MongoDB 驱动（SQL 子集翻译）
│   ├── http.rs       HTTP 驱动公共层（ureq3 / 字面量内联 / Base64）
│   ├── rt.rs         共享 tokio 运行时（异步驱动内部 block_on）
│   ├── sqlbuild.rs   INSERT/UPDATE/DELETE/SELECT/COUNT 组装
│   ├── query.rs      条件与查询描述
│   ├── dal.rs        连接串、Dal、结构同步、实体表操作
│   ├── cache.rs      实体缓存 / 单对象缓存（对应 Meta.Cache / Meta.SingleCache）
│   ├── reverse.rs    反向工程：数据库结构 → EntityModel / Model.xml（对应 DAL.GetTables）
│   ├── entity.rs     Entity trait（对象实体的 CRUD/查询默认实现）
│   ├── shards.rs     分表（TimeShardPolicy：路由/跨表查询分页/自动建表，对齐 C# Shards）
│   ├── snowflake.rs  雪花算法（与 C# NewLife.Data.Snowflake 位级互通）
│   ├── db_service.rs 远程服务层 + HTTP 客户端（DbServer/DbClient，DbTable v3 二进制互通）
│   ├── network.rs    provider=network 驱动（转发 SQL、登录探明远端类型、远端表结构探测）
│   ├── driver_pack.rs 驱动包按需分发（DriverManager：下载/验签/拉起 dbserver，`--features driver-pack`）
│   ├── backup.rs     数据备份/恢复/同步（DbPackage 文件格式，与 C# 互认）
│   ├── meta.rs       在线库管理（建/删/存库，表/列/索引/注释 DDL）
│   ├── navigation.rs 导航属性注册表与装载（HasOne/HasMany）
│   ├── codegen.rs    Model.xml → Rust 对象实体
│   ├── bin/
│   │   └── rcodegen.rs   实体生成命令行工具
│   └── error.rs      统一错误
├── examples/
│   ├── dbserver.rs   参考服务端宿主（DbService → 极简 HTTP，对齐 C# DbServer）
│   └── driver_fetch.rs 驱动包按需分发演示（下载 → 验签 → 拉起 → network 连接）
└── tests/
    ├── fixtures/wms_model_sample.xml   生产模型快照固件（7 张表 / 8 种类型）
    ├── fixtures/dbtable_v3_sample.bin  DbTable v3 二进制黄金样本（真实 C# NewLife.Core 生成）
    ├── entity_layer.rs                 对象实体端到端（insert/save/update/delete）
    ├── model_e2e.rs                    固件端到端（方言 DDL / SQLite CRUD / 代码生成）
    ├── mysql_e2e.rs                    MySQL 真实库端到端（RCODE_MYSQL 门控）
    ├── remote_e2e.rs                   PostgreSQL / SQL Server / Oracle / network 端到端（环境变量门控）
    ├── reverse_e2e.rs                  反向工程 roundtrip（固件建库 → 反向 → 逐列对比 → 再生成实体）
    ├── shards_e2e.rs                   分表端到端（时间/雪花分表、跨表分页、自动建表、AutoShard）
    └── live_sqlite_e2e.rs              真实 SQLite 历史库副本兼容性验证（RCODE_LIVE_DB + RCODE_MODEL 门控）
```

---

## 六、补迁移进度（按“完整功能迁移、可直接切换 C# 项目”标准）

### 与 DH.NCode 的已知差距（2026-10-22 全量盘点）

| 能力 | C# 位置 | 本库 | 业务价值 / 性能影响 |
|------|---------|------|-------------------|
| ~~`FieldCache<T>`~~ | `Cache/FieldCache.cs` | ✅ **已实现**（`Dal::field_cache` + 生成 `xxx_list`） | 分类/字典下拉：每 10 分钟 1 次 `GROUP BY` |
| ~~`SingleCache` 接入按主键查询~~ | 生成 `return Meta.SingleCache[id]` | ✅ **已接入** `Entity::find`（`MaxCacheCount>0`） | 主键热点读 0 次查询 |
| ~~条件批量更新~~ | `EntityPersistence.Update(where,...)` | ✅ `TableRef::update_where` / `Entity::update_where` | 批量改同值：1 条语句改 N 行 |
| ~~**`AdditionalFields`（原子累加）**~~ | `Entity/IEntityAddition.cs` | ✅ **已实现**（`TableRef::increment` / `increment_by_pk` / `Entity::increment`） | `Count = Count + n` 一条语句内完成，**并发不丢更新** |
| ~~`Valid` / `OnValid` 校验钩子~~ | `Entity.Valid` | ✅ **已实现**（`Entity::validate` + `insert`/`update`/`insert_sharded` 写前拦截 + 生成必填校验 + `save_without_valid`） | 业务：统一校验，失败不发 SQL |
| **`DbCache`**（业务键单实体缓存） | `Cache/DbCache.cs` | **有意不做**（需实体实现 `IDbCache`，本质是业务键缓存） | 用 `SingleCache` / `find_cached_by` / 业务表缓存替代 |
| **`LongCount` 异步刷新** | `EntitySession.LongCount` | ⚠️ `Dal::cached_count` 为**同步** 60s 缓存 | 并发首次各有一次采样（已足够） |
| `InsertOnly` 表跳过更新/查询方法生成 | `EntityBuilder` | ⚠️ 运行时拦截（`insert_only()` 已生成） | DX 为主 |
| `Fields` 静态列元数据（`Order._.Name`） | `EntityBuilder` 生成 | **有意不做** | 运行时用 `TableMeta.columns` / `Entity::columns()` 即可 |
| `Transform` 抽取器 | `Entity/Transform.cs` | **有意不做** | 用普通查询组装 |
| `ValidHelper`（`Object`→强类型转换） | `Common/ValidHelper.cs` | **有意不做** | Rust 强类型 + `DbValue::as_*`；无装箱转换需求 |
| `KeyedLocker`（8 桶键锁） | `Common/KeyedLocker.cs` | **有意不做** | 单机并发可用 `Mutex`/分片锁自建；跨进程去重应用层解决 |
| `SearchBuilder`（UI 搜索→Where） | `Code/SearchBuilder.cs` | **有意不做** | `Where::new().like(..)` 组合即可 |
| `WindowFunction`（行号/排名） | `DataAccessLayer/WindowFunction.cs` | **有意不做** | 需要时在 `Query` 里手写 SQL 片段 |
| `Membership/*`（用户/角色/菜单/部门/地区） | `Membership/` | **有意不做** | .NET 特定（`IArea`/`IManageProvider`）；各项目用 `Pek.RAdmin` 或自研 |
| 读写分离 `IgnoreTimes` | `ReadWriteStrategy` | **有意不做** | 用 `set_primary_only` 替代 |
| Oracle/MySQL 参数数组式批量 Update | `IDbSession` | **有意不做** | 逐条回退语义等价 |
| `HtmlBuilder`（Razor 页面生成） | `Code/HtmlBuilder.cs` | **有意不做** | 由 C# XCodeTool 继续使用 |

> 性能与资源审计：见 [docs/审计报告-性能与资源-2026-10-22.md](docs/审计报告-性能与资源-2026-10-22.md)
> （含热路径微基准、内存/锁清单、数据库压力对比；本轮修复了模型表查找 9.8× 回退）。
>
> **Rust 增强（C# 无对应 API）**：条件更新（CAS / 乐观锁）
> `TableRef::update_if` / `Entity::update_if_unchanged`——旧值进 `WHERE`，多应用共享表并发写不覆盖别人的列；
> 审计（零线程/零每实体内存、+20% 写入开销）：见
> [docs/审计报告-性能与资源-2026-10-23-CAS条件更新.md](docs/审计报告-性能与资源-2026-10-23-CAS条件更新.md)。

> 本轮已补齐：**`InsertOnly`（仅插入表）**、**`IsView`（视图禁写 + 跳过迁移）**、
> **`MaxCacheCount`（小表自动走实体缓存 + 唯一索引 `find_by_xxx` 生成 + 60s 行数缓存）**、
> **读写分离与只读连接**、**实体脏字段更新**、**批量写入族**、**缓存一致性（Blocking/SWR）+ 单飞刷新**、
> **`Valid` 校验链（`validate` + 生成必填校验 + `save_without_valid`）**、
> **`AdditionalFields` 原子累加（`increment`）**。
>
> 驱动层能力对齐（2026-10-22 第十二轮）：**SQLite 语句缓存 + 参数借用**（`prepare_cached`、`ValueRef`）、
> **MySQL 语句缓存**（`stmt_cache_size(64)`）、**PostgreSQL / SQL Server 参数借用化**（Text/Blob 不再逐列复制）。

**已完成（2026-09-27 补迁移批次）**：

1. **TLS** ✅ MySQL/PostgreSQL 内置 native-tls（缺省 Preferred/Prefer 可回退；Required/Require/VerifyCA/VerifyFull 分级校验；根证书 `SslCa`/`CertificateFile`/`Root Certificate`）；Oracle 支持 `Protocol=tcps`；**PEM 客户端证书** ✅ 新增 `tls-rustls` 后端（`--no-default-features --features tls-rustls`；MySQL `SslCert`/`SslKey`、PG `SSL Certificate`/`SSL Key` 生效）
2. **连接池** ✅ `pool`（对齐 C# `ConnectionPool`：Min=CPU(2–8)/Max=1000/空闲 30s；`Pooling=false` 关闭；`pool_stats`/`clear_pool`）
3. **多库反向工程与结构比对** ✅ `catalog` 覆盖除 MongoDB 外全部驱动（含索引/唯一约束）；`sync_schema` 为既存表补建缺失索引；新增 `diff_schema`（缺失/多余的表/列/索引 + 类型差异报告 + ALTER 脚本导出）
4. **异步门面** ✅ `async_dal`（tokio `spawn_blocking` 统一包装全驱动的同步内核；`run`/`with_session` 可覆盖全部同步 API，含表/实体操作）
5. **代码生成增强** ✅ 枚举字段映射（membership 已知枚举 → 真实 Rust 枚举；未知枚举按整型并注明）；`AuditExt` 审计字段访问；`#[derive(Entity)]` 属性宏（crate `pek-rcode-derive`）
6. **分布式缓存失效适配** ✅ `RedisVersionStore`（feature `redis`；底层为 **Pek.RRedis**（DH.NRedis 的 Rust 实现）自研客户端，连接串/键名与 C# 一致，跨语言可互相感知失效）
7. **DataSimulation** ✅ `simulation`（随机造数 + 分批事务 + TPS 统计）
8. **基础库下沉** ✅ 时间文本格式/解析、MD5 摘要、文本文件读写（BOM 兼容）等基础方法下沉到 **DH.RustBase**（crate `dhrust` 0.1.4）；Pek.RCode 与 Pek.RRedis 均已 path 依赖复用（不再各自内联实现）
9. **远程服务协议互通** ✅ `/Db/Query` 采用 NewLife **DbTable v3 二进制**（`dbtable` 模块：7 位压缩整数、大端浮点、Decimal 四元组、DateTime 刻度、`System.Byte[]`/`Guid`）；`DbService::query_packet` 输出报文、`DbClient::query_rowset` 自动识别二进制（C# `DbServer`）与 JSON（Rust 宿主）应答；黄金样本由**真实 C# NewLife.Core** 生成，编码**逐字节一致**、双向互读验证通过
10. **MSPageSplit（可选能力）** ✅ `PageStyle::RowNumber`（`Query::page_style`）：SQL Server 2005/2008 的 `ROW_NUMBER()` 双层分页（对齐 `MSPageSplit.RowNumber`，含无排序兜底）；DH.NCode 现行默认仍为 2012+ `OFFSET..FETCH`，Rust 默认行为与其保持一致
11. **`provider=network` 远程驱动** ✅ `network` 模块（对齐 `Database/Network.cs`：`Server`/`Database`/`Password` → `DbClient`，`Dal::open` 登录探明远端类型后委托其格式化/分页）；SQL 转发占位符改写为远端命名式（`@p0`/`:p0`/`?p0`，与 C# `FormatParameterName`/`ConvertParameters` 一致）、插入走远端 `Db/InsertAndGetIdentity`、`sync_schema` 不建表（对齐 `NetworkMetaData` 空实现）、事务明确拒绝；另附 `examples/dbserver` 参考宿主；**实机联调**：Rust ↔ Rust 与 **Rust ↔ 真实 C# `DbServer`**（本机 DH.NCode net10.0 产物）全链路双向通过（登录探明类型含 NewLife 数字枚举、转发建表、实体增删改查、自增回写、分页、事务拒绝；NULL 参数内联与表探测已按实测校正）；两处 **C# 侧已知缺陷**（已对拍定性）：① `ToPacket()` 对同列跨行混合存储类型（如 decimal 整数值行存 INTEGER）会抛 `InvalidCastException`（C# 源码注释已标注该问题）；② `DbClient.GetTablesAsync` 以 `GetAsync<String>` 请求返回 JSON 数组的 `Db/GetTables`，**C#↔C# 对拍亦抛** `Unable to convert to type [System.String]!`——Rust 服务端应答形状与 C# 服务端一致，不受影响
12. **`DAL_Backup`（备份/恢复/同步）** ✅ `backup` 模块：单表备份到 DbTable v3 文件（`.gz` 自动 GZip）、多表 zip 包（`{连接名}.xml` 模型 + `{实体名}.table`）、`restore`/`restore_all`（表名可从包内推导、`set_schema` 自动建表）、跨库 `sync_table`/`sync_all`；表头列名为实体属性名、行数上限 i32、NULL 折叠为类型默认值，均与 C# 一致；**C#↔Rust 双向实测互认**（C# `DbPackage` 导出 → Rust 恢复、Rust 备份 → C# 恢复，逐值核对一致，`RCODE_BACKUP_IMPORT`/`RCODE_BACKUP_EXPORT` 门控用例）
13. **`DbMetaData` 在线库管理** ✅ `meta` 模块：建库/删库/存在性（文件库=文件操作；SQL 库按方言语句与元数据查询，逐一对齐各驱动覆写）、建表/删表（Firebird 连带序列）、列增/改/删、索引建/删、表列注释（`Comment On`/`Alter .. Comment`/`sp_addextendedproperty`）；无能力库返回 `false`（对齐 C# 空语句）
14. **导航属性与行访问器** ✅ `navigation` 模块：`NavigationRegistry`（HasOne/HasMany，本地或进程级）+ `load_one`/`load_many` + `Entity::load`/`from_rows`（行集→实体，对应 `DataRowEntityAccessor.LoadData`）；C# 的 LINQ `Include`/反射注值在 Rust 无对应机制，以“注册表 + 显式装载”为对等能力面
15. **驱动包按需分发（DriverManager）** ✅ `driver_pack` 模块（feature `driver-pack`）：应用按 `driver-*` 特性裁剪后，运行时从 **Pek.RPanlServer 组件源**（管理员「下载管理」；`/components/catalog.json` 同址 `.sig` 为 Ed25519 签名，与插件源同一把平台密钥）按需下载 `dbserver` 驱动包（SHA-256 强制校验）→ 解压本地缓存（`{cache}/{组件}/{版本}/`，临时目录 + 原子改名）→ 回环拉起宿主（端口 0 自动分配 + 一次性令牌）→ 解析就绪行 → 返回 `provider=network` 连接串；相同连接串复用宿主、`ensure_updated` 联网检查新版本、组件源不可用时回退本地缓存、`reap_idle` 空闲回收、析构自动停止全部宿主；驱动包由 `scripts/pack-drivers.ps1` 按驱动裁剪构建（实测 MySQL 2.4MB / PostgreSQL 2.2MB zip；VastBase 为独立组件 `dbserver-vastbase`，与 PostgreSQL 共享驱动实现）；`examples/driver_fetch` 演示全流程（本机实测：平台下载 → 验签 → 拉起 → network 登录探明类型 → 回收，组件源不可达时离线降级正常）
16. **分表（`Shards` / `EntitySplit`）** ✅ `shards` 模块 + `snowflake` 模块：`TimeShardPolicy`（`TablePolicy`/`ConnPolicy`/`Step`/Level 与 C# 逐语义对齐，表名渲染含 .NET 日期格式子集 → 与 C# 共用同一批分表）；实体分表 CRUD（`insert_sharded`/`update_sharded`/`delete_sharded`/`save_sharded`/`find_sharded`，**写入自动建表**对齐 `EntitySession.CheckTable`、雪花主键自动生成并回写对应 `AutoFillSnowIdPrimaryKey`）；跨表查询 `query_sharded`（条件推导多表 + `FixOrder` + 跨表续页/跳过扣减，即 C# `FindAll` 分表分支全语义）、`count_sharded`（逐表求和）、`delete_where_sharded`、`auto_shard`（区间遍历仅走已存在分表）；`Where` 条件推导 `shards_of`/`shards_of_trim`（含 C# Trim 优化）；`rcodegen` 识别 `DataScale="timeShard:..."` 生成 `shard_policy()` 与 `set_field`（生成代码已编译验证）；**自动分库执行**：连接注册表（`register_connection`/`unregister_connection`，对应 C# `DAL.AddConnStr`/`DAL.Create`，名称大小写不敏感）按连接名自动路由，未注册连接名按 C# 规则自动落为 `{数据目录}/{连接名}.db`（`set_auto_db_dir` 可覆盖，连接名合法性校验同 C#）——跨库查询/计数/删除/遍历/删表与实体 CRUD **全自动切换会话**（跨库端到端用例已覆盖）
17. **批量写入（`EntityExtension` / 数据库批能力）** ✅ `dialect`/`sqlbuild`/`dal`/`entity`/`entity_queue`：`TableRef::insert_batch`（**多行 `VALUES`**，按数据库单语句参数上限与 `batch_size` 分块；SQLite/MySQL/PostgreSQL/SQL Server/DuckDB 方言直写，其余数据库自动回退逐行）、`TableRef::delete_by_pk_values`（主键 `IN` 分批）；实体层 `insert_batch` / `insert_batch_sharded`（**对齐 C# `Insert(list)` 分表分支：提前计算分片 → 按（连接, 物理表）分组 → 分组批量插入**；跨库自动路由、雪花主键逐行生成回写、首行自增列为 0 时整批排除自增列——与 C# `BuildInsertColumns`/`BatchInsert` 一致）/ `save_batch` / `save_batch_sharded`（**对齐 C# `Save(list)`**：逐实体按 `save` 规则拆分——自增列 0/缺失或主键全空视为新增，其余更新/查库判定——新增合并批插、已存在逐条更新；分表版自动路由）/ `delete_batch` / `delete_batch_sharded`；**`SaveAsync` 等价物**：`Entity::enqueue_save` 入队（新增 → 插入入队合并批插；其余 → Upsert 入队）+ `EntityQueue::flush` 连续段自动合并批量（对应 C# `OnProcess` 的 `batch.Insert`/`batch.Save`；差异：无内置定时器与 `msDelay` 延迟集合、无同实体去重、不感知分表——定时刷入由调用方用 `dhrust::threading::Timer` 或异步任务驱动，分表批量落库用 `save_batch_sharded`）；默认批 5000/删除批 1000（对齐 C# `GetBatchSize`/删除分批；事务由调用方按需 `begin/commit` 包裹，同 C# 不做隐式事务）；**实测（SQLite, release 构建）**：普通插入 2000 行 62.2ms → 4.1ms（**15.3x**）、分表插入 3000 行/30 表 164.4ms → 31.5ms（**5.2x**）、分库分表 1000 行/2 库 56.9ms → 43.5ms（**1.3x**，分片越小单表批越小、收益越低）、主键删除 2000 行 23.3ms → 0.9ms（**25.8x**）；基准用例 `cargo test --test batch_e2e -- --ignored --nocapture`。**批量族全量补全（2026-10-09，对照 DH.NCode 逐项审计）**：`TableRef::write_batch`（Insert/InsertIgnore/Replace/Upsert 四模式多行实现 + 方言不支持时回退逐行/报错——与 C# 同矩阵）、实体族 `insert_ignore_batch` / `replace_batch` / `upsert_batch` / `upsert_batch_sharded` / `update_batch` / `update_batch_sharded`、`TableRef::delete_where_batched`（对应 C# `EntityPersistence.Delete(where, maximumRows)`：默认 10000/批、100ms 批间隙、`max_rows` 截断；MySQL `LIMIT`、SQL Server `TOP`、PostgreSQL `ctid`、Oracle `ROWID+ROWNUM`、SQLite `rowid`（本库增强）、其余方言回退一次性删除）、导航批量装载 `Navigation::load_ones` / `load_manys`（对应 LINQ `BatchLoadNavigations`：一次 `IN` 查询按值分组）；**审计已核对无需补齐**：备份分页读取（`DbPackage` 5000/页）、`BatchFinder`、队列连续段合并；**有意不做**：`Transform` 抽取器、脏跟踪（`Dirtys`/`UpdateColumns`）、Oracle/MySQL 参数数组式批量 Update（逐条回退语义等价）

**完整性审计缺口已全部落地（2026-09-27）**：

- 四项新发现（network 驱动 / DAL_Backup / DbMetaData / 导航与访问器）均已实现并测试（见上 11–14），无待补项

**边界确认（非待办）**：

- `HtmlBuilder`（Razor 页面）与 CubeBuilder/CustomBuilder（C# 框架产物）由 C# 侧 XCodeTool 继续使用；`Model.xml` 双端共用不受影响，Rust 侧以实体/模型/接口/搜索生成为对等能力

---

## 七、迁移建议（C# → Rust 渐进路径）

1. **只读先行**：Rust 侧先承接报表、统计、日志消费等只读任务（与 C# 共用 `DG.db`，WAL 并发无冲突）
2. **小写入试点**：从独立表（如设备日志、扫码记录）开始迁移写路径，验证双端行为一致
3. **保持模型唯一来源**：`Model.xml` 仍由 C# 侧维护（xcode 命令继续使用），Rust 每次构建读取同一文件
4. **切换业务用例**：一个用例（Controller/Action）一个用例地迁移，写路径尽量整体切换，避免双写一致性问题
5. **CI 建议**：在流水线中对目标库执行 `sync_schema()`（增量安全），并对比模型与库结构差异

---

## 八、许可

MIT
