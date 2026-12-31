//! SurrealDB 真库回归：SurrealQL 原生驱动（HTTP `POST /sql`）。
//!
//! 守三件事：
//! 1. `Provider=SurrealDB`（及别名 `surreal` / `sdb`）解析为 [`DatabaseKind::SurrealDb`]；
//! 2. SurrealQL 方言的建表（`DEFINE TABLE` / `FIELD` / `SEQUENCE` / `INDEX`）能真建出来，
//!    `sync_schema` 首次建表 + 二次幂等；
//! 3. `TableRef` 的 CRUD 走通：`insert`（自增 Id 从 `INSERT … RETURN` 的记录里回读）、
//!    `find_by_pk`、`query`、`count`、`update_where`、`delete_where`；
//! 4. 向量列（`array<float, N>`）+ HNSW / FULLTEXT / UNIQUE 索引的 `DEFINE INDEX` 能建出来；
//! 5. 反向工程（`INFO FOR DB` / `INFO FOR TABLE`）读回表、列、索引。
//!
//! 运行方式（连接串请指向**测试库**）：
//!
//! ```powershell
//! $env:RCODE_SURREAL = "Server=127.0.0.1;Port=8000;Namespace=rcode;Database=rcode_test;Uid=root;Pwd=root;Provider=SurrealDB"
//! cargo test --no-default-features --features "driver-mysql,tls-native,database,driver-surreal" --test surreal_live -- --test-threads=1
//! ```
//!
//! 安全说明：只创建/删除 `rcode_sr_` 前缀的专用表，不触碰其它表。

use pek_rcode::{Dal, DatabaseKind, DbValue, EntityModel, Query, RowSet, Where};

/// 用例共用同一张表（每个用例开头清理并重建），必须串行。
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 专用测试模型（表名统一 `rcode_sr_` 前缀）
const MODEL: &str = r#"<EntityModel><Tables>
  <Table Name="SrTestItem" TableName="rcode_sr_item" Description="SurrealDB 驱动测试明细">
    <Columns>
      <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
      <Column Name="Code" DataType="String" Length="50" />
      <Column Name="Amount" DataType="Decimal" Precision="18" Scale="4" Nullable="True" />
      <Column Name="CreateTime" DataType="DateTime" Nullable="True" />
      <Column Name="Flag" DataType="Boolean" />
    </Columns>
    <Indexes>
      <Index Columns="Code" Unique="True" />
    </Indexes>
  </Table>
</Tables></EntityModel>"#;

/// 向量 + 全文 + HNSW 模型
const VECTOR_MODEL: &str = r#"<EntityModel><Tables>
  <Table Name="SrDoc" TableName="rcode_sr_doc">
    <Columns>
      <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
      <Column Name="Body" DataType="String" Length="200" Nullable="True" />
      <Column Name="Emb" DataType="Vector" Length="4" VectorType="FLOAT16" Nullable="True" />
    </Columns>
    <Indexes>
      <Index Name="ix_sr_doc_body_ft" Columns="Body" Type="FullText" />
      <Index Name="ix_sr_doc_emb_hnsw" Columns="Emb" Type="HNSW" Metric="Cosine" M="8" EfConstruction="64" />
    </Indexes>
  </Table>
</Tables></EntityModel>"#;

fn connection_string() -> Option<String> {
    std::env::var("RCODE_SURREAL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn open(xml: &str) -> Dal {
    let conn = connection_string().expect("调用方应先检查环境变量");
    Dal::open_with_model(&conn, EntityModel::parse(xml).unwrap()).unwrap()
}

fn cleanup(dal: &Dal, tables: &[&str]) {
    if let Ok(mut session) = dal.open_session() {
        for t in tables {
            let _ = session.execute(&format!("REMOVE TABLE IF EXISTS {t}"), &[]);
        }
    }
}

fn cell_text(set: &RowSet, row: usize, column: &str) -> String {
    set.rows
        .get(row)
        .and_then(|r| r.get_by_name(column))
        .map(|v| v.to_text())
        .unwrap_or_default()
}

/// provider 别名都解析为 `DatabaseKind::SurrealDb`。
#[test]
fn surreal_provider_alias_parses() {
    let Some(conn) = connection_string() else {
        eprintln!("未设置 RCODE_SURREAL，跳过 SurrealDB 驱动用例");
        return;
    };
    for alias in ["SurrealDB", "surrealdb", "surreal", "sdb"] {
        let raw = conn
            .replace("Provider=SurrealDB", &format!("Provider={alias}"))
            .replace("provider=surreal", &format!("provider={alias}"))
            .replace("provider=SurrealDB", &format!("provider={alias}"));
        let dal = Dal::open(&raw).unwrap();
        assert_eq!(
            dal.kind(),
            DatabaseKind::SurrealDb,
            "provider={alias} 应解析为 SurrealDb"
        );
    }
}

/// 建表（DEFINE TABLE / FIELD / SEQUENCE / INDEX）→ 幂等 → CRUD 全套。
#[test]
fn surreal_crud_and_sync_schema() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if connection_string().is_none() {
        eprintln!("未设置 RCODE_SURREAL，跳过 SurrealDB 驱动用例");
        return;
    }
    let dal = open(MODEL);
    cleanup(&dal, &["rcode_sr_item"]);

    let report = dal.sync_schema().unwrap();
    assert!(
        report.created_tables.iter().any(|t| t == "rcode_sr_item"),
        "首次同步应建表：{report:?}"
    );
    // 二次同步幂等（表已在，不再建索引/加列）
    let again = dal.sync_schema().unwrap();
    assert!(again.created_tables.is_empty(), "二次同步不应再建表：{again:?}");

    let mut session = dal.open_session().unwrap();
    let table = dal.table("SrTestItem").unwrap();

    // INSERT：自增 Id 由 DEFAULT sequence::nextval(…) 生成，从返回记录里回读
    let id = table
        .insert(
            session.as_mut(),
            &[
                ("Code", DbValue::Text("SR-0001".into())),
                // SurrealDB 是 SCHEMAFULL 强类型：decimal 列必须传 Decimal（传 Text 会报
                // `Couldn't coerce … Expected none | decimal but found '12.5'`）
                ("Amount", DbValue::Decimal("12.5".parse().unwrap())),
                ("Flag", DbValue::Bool(true)),
            ],
        )
        .unwrap();
    assert!(id > 0, "自增 Id 应从 INSERT 返回记录里读到：{id}");

    let row = table
        .find_by_pk(session.as_mut(), &[DbValue::Int(id)])
        .unwrap()
        .expect("按主键应查回一行");
    assert_eq!(row.get_by_name("Code").and_then(DbValue::as_str), Some("SR-0001"));

    // count
    let total = table.count(session.as_mut(), None).unwrap();
    assert_eq!(total, 1, "count 应为 1");

    // query（ORDER BY + LIMIT）
    let mut q = Query::new();
    q.select = vec!["Id".into(), "Code".into()];
    q.limit = Some(10);
    let set = table.query(session.as_mut(), &q).unwrap();
    assert_eq!(set.len(), 1);
    assert_eq!(cell_text(&set, 0, "Code"), "SR-0001");

    // update_where
    let mut filter = Where::new();
    filter = filter.eq("Code", DbValue::Text("SR-0001".into()));
    let n = table
        .update_where(
            session.as_mut(),
            &[("Code", DbValue::Text("SR-0002".into()))],
            &filter,
        )
        .unwrap();
    assert_eq!(n, 1, "update_where 应改 1 行");

    // 唯一索引：同 Code 再插一条应失败
    let dup = table.insert(
        session.as_mut(),
        &[("Code", DbValue::Text("SR-0002".into())), ("Flag", DbValue::Bool(false))],
    );
    assert!(dup.is_err(), "唯一索引应拦住重复 Code：{dup:?}");

    // delete_where
    let mut del = Where::new();
    del = del.eq("Code", DbValue::Text("SR-0002".into()));
    let dn = table.delete_where(session.as_mut(), &del).unwrap();
    assert_eq!(dn, 1, "delete_where 应删 1 行");
    assert_eq!(table.count(session.as_mut(), None).unwrap(), 0);

    cleanup(&dal, &["rcode_sr_item"]);
}

/// 向量列 + HNSW / FULLTEXT：DDL 能建、`INFO FOR TABLE` 读得回、反向工程读得出。
#[test]
fn surreal_vector_and_fulltext_index() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if connection_string().is_none() {
        eprintln!("未设置 RCODE_SURREAL，跳过 SurrealDB 驱动用例");
        return;
    }
    let dal = open(VECTOR_MODEL);
    cleanup(&dal, &["rcode_sr_doc"]);

    let report = dal.sync_schema().unwrap();
    assert!(report.created_tables.iter().any(|t| t == "rcode_sr_doc"));

    let mut session = dal.open_session().unwrap();
    let info = session
        .query("INFO FOR TABLE rcode_sr_doc", &[])
        .unwrap();
    let row = info.rows.first().expect("INFO FOR TABLE 应有一行");
    let indexes = row.get_by_name("indexes").map(DbValue::to_text).unwrap_or_default();
    assert!(
        indexes.contains("ix_sr_doc_body_ft") && indexes.contains("FULLTEXT"),
        "应有 FULLTEXT 索引：{indexes}"
    );
    assert!(
        indexes.contains("ix_sr_doc_emb_hnsw") && indexes.contains("HNSW"),
        "应有 HNSW 索引：{indexes}"
    );
    let fields = row.get_by_name("fields").map(DbValue::to_text).unwrap_or_default();
    assert!(fields.contains("array<float"), "Emb 列应为 array<float, N>：{fields}");

    // 插一条向量并 KNN 查回来（`<|1, COSINE|>` 算子）
    let table = dal.table("SrDoc").unwrap();
    let _ = table
        .insert(
            session.as_mut(),
            &[
                ("Body", DbValue::Text("hello surreal".into())),
                ("Emb", DbValue::Text("[1,0,0,0]".into())),
            ],
        )
        .unwrap();
    let knn = session
        .query(
            "SELECT * FROM rcode_sr_doc WHERE Emb <|1, COSINE|> [1,0,0,0]",
            &[],
        )
        .unwrap();
    assert_eq!(knn.len(), 1, "KNN 应查回 1 条：{:?}", knn.rows.len());

    // 反向工程：表/列/索引都能读回
    let tables = dal.read_tables(session.as_mut()).unwrap();
    let doc = tables
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case("rcode_sr_doc"))
        .expect("反向工程应读回 rcode_sr_doc");
    let emb = doc
        .columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case("Emb"))
        .expect("应读回 Emb 列");
    assert_eq!(emb.data_type, pek_rcode::DataType::Vector);
    assert_eq!(emb.length, 4);

    cleanup(&dal, &["rcode_sr_doc"]);
}

/// **原生批量插入**（WS `insert` RPC，JSON 对象数组）：1200 行（3 批 × 400）值要原样读回。
///
/// 实测吞吐（`bench_surreal_insert.py`，8000 行）：文本 `INSERT … VALUES` ≈ 2000 行/秒；
/// RPC `insert` 批 2000 行 ≈ 8784 行/秒（4.4×）。本用例守「值都对、行数都对」：
/// decimal 12.5 / datetime / bool / 唯一索引（重复 Code 要报错）。
#[test]
fn surreal_native_bulk_insert_via_rpc() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if connection_string().is_none() {
        eprintln!("未设置 RCODE_SURREAL，跳过 SurrealDB 驱动用例");
        return;
    }
    let dal = open(MODEL);
    cleanup(&dal, &["rcode_sr_item"]);
    dal.sync_schema().unwrap();
    let table = dal.table("SrTestItem").unwrap();
    let mut session = dal.open_session().unwrap();

    let when = chrono::NaiveDate::from_ymd_opt(2026, 12, 31)
        .unwrap()
        .and_hms_opt(10, 0, 0)
        .unwrap();
    let rows: Vec<Vec<(&str, DbValue)>> = (0..1200)
        .map(|i| {
            vec![
                ("Code", DbValue::Text(format!("SR-BI-{i:04}"))),
                ("Amount", DbValue::Decimal("12.5".parse().unwrap())),
                ("CreateTime", DbValue::DateTime(when)),
                ("Flag", DbValue::Bool(i % 2 == 0)),
            ]
        })
        .collect();

    // 驱动自述能走原生（WS 可用 + 值都可无损 JSON 化）
    let probe: Vec<Vec<DbValue>> = vec![
        vec![
            DbValue::Text("x".into()),
            DbValue::Decimal("12.5".parse().unwrap()),
            DbValue::DateTime(when),
            DbValue::Bool(true),
        ],
        vec![DbValue::Null, DbValue::Null, DbValue::Null, DbValue::Null],
    ];
    assert!(
        session.can_insert_rows_native(&["Code", "Amount", "CreateTime", "Flag"], &probe),
        "SurrealDB WS 路径应声明可走原生批量插入"
    );

    // 1200 行 / 批 300 = 4 块 → 走**多连接并行**原生批量插入路径（见 dal.rs 的 try_parallel_native_insert）
    let affected = table.insert_batch(session.as_mut(), &rows, Some(300)).unwrap();
    assert_eq!(affected, 1200, "四批共应写入 1200 行");

    let counted = session
        .query("SELECT count() FROM rcode_sr_item GROUP ALL", &[])
        .unwrap();
    assert_eq!(counted.len(), 1);
    assert_eq!(
        counted.rows[0]
            .get_by_name("count")
            .and_then(DbValue::as_i64)
            .unwrap_or(-1),
        1200,
        "库里应真有 1200 行"
    );

    // 值要原样读回（decimal 精度、datetime、bool、Code）
    let one = session
        .query("SELECT * FROM rcode_sr_item WHERE Code = 'SR-BI-0007'", &[])
        .unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(cell_text(&one, 0, "Amount"), "12.5");
    assert!(
        cell_text(&one, 0, "CreateTime").starts_with("2026-12-31"),
        "时间应读回：{}",
        cell_text(&one, 0, "CreateTime")
    );
    // 7 是奇数 → Flag=false（直接比值：`to_text()` 对布尔按 XCode 口径输出 1/0）
    assert_eq!(
        one.rows[0].get_by_name("Flag"),
        Some(&DbValue::Bool(false)),
        "布尔列应原样读回 false"
    );

    // 唯一索引仍生效：重复 Code 必须失败（不能因为走 RPC 就绕过约束）
    let dup = vec![vec![
        ("Code", DbValue::Text("SR-BI-0007".into())),
        ("Amount", DbValue::Decimal("1".parse().unwrap())),
        ("CreateTime", DbValue::DateTime(when)),
        ("Flag", DbValue::Bool(true)),
    ]];
    assert!(
        table.insert_batch(session.as_mut(), &dup, None).is_err(),
        "重复 Code 应被唯一索引拒绝"
    );

    drop(session);
    cleanup(&dal, &["rcode_sr_item"]);
}

/// SurrealDB 自增序列的 `BATCH` 调优：
/// - 新建表用 `BATCH 1000`（实测 `BATCH 1` 每行 nextval 落盘，写入只有 1/7：2,488 → 17,593 行/秒）；
/// - 老表（库里还是 `BATCH 1`）在 `sync_schema` 时**原地升级**，且**不重置计数器**
///   （`OVERWRITE` 会把 nextval 打回 START → 必须 START = max(Id)+1，否则主键重复）。
#[test]
fn surreal_identity_sequence_batch_upgrade() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if connection_string().is_none() {
        eprintln!("未设置 RCODE_SURREAL，跳过 SurrealDB 驱动用例");
        return;
    }
    let dal = open(MODEL);
    cleanup(&dal, &["rcode_sr_item"]);
    let mut session = dal.open_session().unwrap();
    let seq = "seq_rcode_sr_item_Id";
    session
        .execute(&format!("REMOVE SEQUENCE IF EXISTS {seq}"), &[])
        .unwrap();

    // 1) 新建表：序列应是 BATCH 1000
    dal.sync_schema().unwrap();
    let def = sequence_definition(&mut session, seq);
    assert!(
        def.contains("BATCH 1000"),
        "新建表的自增序列应为 BATCH 1000，实得：{def}"
    );

    // 2) 模拟「老版本建的表」：把序列打回 BATCH 1 START 1，写 5 行拿到 Id 1..5
    session
        .execute(
            &format!("DEFINE SEQUENCE OVERWRITE {seq} BATCH 1 START 1"),
            &[],
        )
        .unwrap();
    let table = dal.table("SrTestItem").unwrap();
    let when = chrono::NaiveDate::from_ymd_opt(2026, 12, 31)
        .unwrap()
        .and_hms_opt(10, 0, 0)
        .unwrap();
    let rows: Vec<Vec<(&str, DbValue)>> = (0..5)
        .map(|i| {
            vec![
                ("Code", DbValue::Text(format!("SR-SEQ-{i}"))),
                ("Amount", DbValue::Decimal("1.5".parse().unwrap())),
                ("CreateTime", DbValue::DateTime(when)),
                ("Flag", DbValue::Bool(i % 2 == 0)),
            ]
        })
        .collect();
    assert_eq!(
        table.insert_batch(session.as_mut(), &rows, None).unwrap(),
        5
    );
    assert_eq!(max_identity(&mut session), 5, "BATCH 1 下应拿到 Id 1..5");

    // 3) 再 sync_schema：应把序列升级成 BATCH 1000，且 START = max(Id)+1 = 6（不是重置回 1）
    dal.sync_schema().unwrap();
    let def = sequence_definition(&mut session, seq);
    assert!(
        def.contains("BATCH 1000"),
        "老表的 BATCH 1 序列应被就地升级为 BATCH 1000，实得：{def}"
    );
    assert!(
        def.contains("START 6"),
        "升级后的 START 应为 max(Id)+1 = 6（不重置计数器），实得：{def}"
    );

    // 4) 再写一行：Id 应是 6（若被重置成 1 这里会撞主键/断言失败）
    let one: Vec<Vec<(&str, DbValue)>> = vec![vec![
        ("Code", DbValue::Text("SR-SEQ-NEXT".into())),
        ("Amount", DbValue::Decimal("1.5".parse().unwrap())),
        ("CreateTime", DbValue::DateTime(when)),
        ("Flag", DbValue::Bool(true)),
    ]];
    table.insert_batch(session.as_mut(), &one, None).unwrap();
    assert_eq!(
        max_identity(&mut session),
        6,
        "升级后新行 Id 应为 6（序列没被重置）"
    );

    // 5) 二次同步是幂等的：已是 BATCH 1000 → 定义不再变化、也不再重置
    dal.sync_schema().unwrap();
    let def_again = sequence_definition(&mut session, seq);
    assert_eq!(def, def_again, "已是 BATCH 1000 的序列不应被再次改写");

    drop(session);
    cleanup(&dal, &["rcode_sr_item"]);
    let mut session = dal.open_session().unwrap();
    let _ = session.execute(&format!("REMOVE SEQUENCE IF EXISTS {seq}"), &[]);
}

/// 从 `INFO FOR DB` 的 `sequences` 段取某条序列的定义（形如 `DEFINE SEQUENCE … BATCH 1000 START 1`）。
fn sequence_definition(session: &mut Box<dyn pek_rcode::SqlSession>, seq: &str) -> String {
    let info = session.query("INFO FOR DB", &[]).unwrap();
    let text = info
        .first()
        .and_then(|row| row.get_by_name("sequences"))
        .map(|v| v.to_text())
        .unwrap_or_default();
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    parsed
        .get(seq)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// 表 `rcode_sr_item` 当前的 `max(Id)`（空表返回 0）。
fn max_identity(session: &mut Box<dyn pek_rcode::SqlSession>) -> i64 {
    session
        .query(
            "SELECT math::max(Id) AS m FROM rcode_sr_item GROUP ALL",
            &[],
        )
        .unwrap()
        .first()
        .and_then(|row| row.get_by_name("m"))
        .and_then(DbValue::as_i64)
        .unwrap_or(0)
}

/// **WebSocket `/rpc` 专属能力**：真交互事务（HTTP `/sql` 每个请求独立，做不到）。
///
/// 守两件事：`begin → 写 → rollback` 后查不到；`begin → 写 → commit` 后查得到。
/// 注：连接串写 `Transport=http` 时本用例会失败（HTTP 路径的 begin/commit 是空操作），
/// 属于预期——本用例就是用来证明「默认走 WS」这件事真的生效了。
#[test]
fn surreal_websocket_transaction_commit_and_rollback() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if connection_string().is_none() {
        eprintln!("未设置 RCODE_SURREAL，跳过 SurrealDB 驱动用例");
        return;
    }
    let conn = connection_string().unwrap();
    assert!(
        !conn.to_ascii_lowercase().contains("transport=http"),
        "本用例验证 WebSocket 事务，连接串不能强制 Transport=http"
    );
    let dal = open(MODEL);
    cleanup(&dal, &["rcode_sr_tx"]);
    let mut session = dal.open_session().unwrap();
    session
        .execute("DEFINE TABLE IF NOT EXISTS rcode_sr_tx SCHEMALESS", &[])
        .unwrap();

    // 回滚：插入后 rollback → 查不到
    session.begin().unwrap();
    session
        .execute("INSERT INTO rcode_sr_tx { K: 'rolled' }", &[])
        .unwrap();
    let during = session
        .query("SELECT * FROM rcode_sr_tx", &[])
        .unwrap();
    assert_eq!(
        during.len(),
        1,
        "事务内应看到自己写的记录（否则不是真事务）"
    );
    session.rollback().unwrap();
    let after_rollback = session
        .query("SELECT * FROM rcode_sr_tx", &[])
        .unwrap();
    assert_eq!(after_rollback.len(), 0, "回滚后不应看到记录");

    // 提交：插入后 commit → 查得到
    session.begin().unwrap();
    session
        .execute("INSERT INTO rcode_sr_tx { K: 'kept' }", &[])
        .unwrap();
    session.commit().unwrap();
    let after_commit = session
        .query("SELECT * FROM rcode_sr_tx", &[])
        .unwrap();
    assert_eq!(after_commit.len(), 1, "提交后应查得到记录");

    // 事务内批量写必须**退回串行**（多连接没法保持一致的单事务语义），且结果正确：
    // 600 行 / 批 300 = 2 块（不在事务里就会走多连接并行），事务内应逐块走同一条连接，回滚后不残留。
    cleanup(&dal, &["rcode_sr_item"]);
    dal.sync_schema().unwrap();
    let table = dal.table("SrTestItem").unwrap();
    let rows: Vec<Vec<(&str, DbValue)>> = (0..600)
        .map(|i| {
            vec![
                ("Code", DbValue::Text(format!("SR-TX-{i:04}"))),
                ("Amount", DbValue::Decimal("1.25".parse().unwrap())),
                ("CreateTime", DbValue::Null),
                ("Flag", DbValue::Bool(true)),
            ]
        })
        .collect();
    session.begin().unwrap();
    assert!(
        session.in_transaction(),
        "begin 后 in_transaction() 必须为 true（多连接并行靠它退回串行）"
    );
    let affected = table
        .insert_batch(session.as_mut(), &rows, Some(300))
        .unwrap();
    assert_eq!(affected, 600, "事务内两批共应写入 600 行");
    session.rollback().unwrap();
    assert!(
        !session.in_transaction(),
        "rollback 后 in_transaction() 必须复位为 false，否则后续批量写永远串行"
    );
    let leftover = session
        .query("SELECT count() FROM rcode_sr_item GROUP ALL", &[])
        .unwrap();
    // 注：SurrealDB 对空表 `count() … GROUP ALL` 仍会给出 1 行（count=0），故比数值不比行数
    let leftover_count = leftover
        .rows
        .first()
        .and_then(|r| r.get_by_name("count"))
        .and_then(DbValue::as_i64)
        .unwrap_or(0);
    assert_eq!(
        leftover_count, 0,
        "事务内批量写回滚后不应残留记录：{leftover:?}"
    );

    drop(session);
    cleanup(&dal, &["rcode_sr_tx", "rcode_sr_item"]);
}
