//! wodenbase 真库回归：`Provider=WodenBase` 接入、版本串自动识别、DML `RETURNING` 扩展。
//!
//! wodenbase 走 MySQL 协议族（方言/驱动复用 MySQL），所以大部分能力由 MySQL 用例覆盖；
//! 本文件只守三件 wodenbase 特有的事：
//! 1. `Provider=WodenBase`（及别名 `woden` / `wb`）能连、类型归并到 `MySql`；
//! 2. `SELECT VERSION()` 返回 `8.0.46-wodenbase-…` 时自动识别为 wodenbase，打开 `dml_returning`；
//! 3. `TableRef::insert_returning` / `update_where_returning` / `delete_where_returning`
//!    在同一次往返里拿回写后 / 被删的行；普通 MySQL 上这些接口明确报 `Unsupported`。
//!
//! 运行方式（连接串请指向**测试库**）：
//!
//! ```powershell
//! $env:RCODE_WODENBASE = "Server=127.0.0.1;Port=8738;Database=rcode_test;Uid=root;Pwd=root;provider=wodenbase;SslMode=None"
//! cargo test --no-default-features --features "driver-mysql,tls-native,database" --test wodenbase_live -- --test-threads=1
//! ```
//!
//! 安全说明：只创建/删除 `rcode_wb_` 前缀的专用表，不触碰其它表。

use pek_rcode::{Dal, DatabaseKind, DbValue, EntityModel, RowSet, Where};

/// 三个用例共用同一张 `rcode_wb_item`（每个用例开头清理并重建），必须串行。
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 专用测试模型（表名统一 `rcode_wb_` 前缀，避免污染业务库）
const MODEL: &str = r#"<EntityModel><Tables>
  <Table Name="WbTestItem" TableName="rcode_wb_item" Description="wodenbase 驱动测试明细">
    <Columns>
      <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
      <Column Name="Code" DataType="String" Length="50" />
      <Column Name="Amount" DataType="Decimal" Precision="18" Scale="4" Nullable="True" />
      <Column Name="CreateTime" DataType="DateTime" Nullable="True" />
    </Columns>
    <Indexes>
      <Index Columns="Code" Unique="True" />
    </Indexes>
  </Table>
</Tables></EntityModel>"#;

fn connection_string() -> Option<String> {
    std::env::var("RCODE_WODENBASE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn open() -> Dal {
    let conn = connection_string().expect("调用方应先检查环境变量");
    Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap()
}

fn cleanup(dal: &Dal) {
    if let Ok(mut session) = dal.open_session() {
        let _ = session.execute("DROP TABLE IF EXISTS rcode_wb_item", &[]);
    }
}

fn cell_text(set: &RowSet, row: usize, column: &str) -> String {
    set.rows
        .get(row)
        .and_then(|r| r.get_by_name(column))
        .map(|v| v.to_text())
        .unwrap_or_default()
}

/// `Provider=WodenBase` 别名 → MySQL 协议族；版本串 `…-wodenbase-…` → 自动开 RETURNING。
#[test]
fn wodenbase_provider_alias_and_version_detection() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(_) = connection_string() else {
        eprintln!("未设置 RCODE_WODENBASE，跳过 wodenbase 驱动用例");
        return;
    };

    // provider 别名（wodenbase / woden / wb）都归并到 MySQL 协议族
    for alias in ["WodenBase", "wodenbase", "woden", "wb"] {
        let conn = connection_string()
            .unwrap()
            .replace("provider=wodenbase", &format!("provider={alias}"))
            .replace("Provider=WodenBase", &format!("Provider={alias}"))
            .replace("provider=WodenBase", &format!("provider={alias}"));
        let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).unwrap();
        assert_eq!(dal.kind(), DatabaseKind::MySql, "provider={alias} 应归并到 MySql");
    }

    let dal = open();
    dal.detect_server().unwrap();
    let info = dal.server_info().expect("连接成功后应有服务端版本信息");
    assert!(
        info.is_wodenbase,
        "版本串应识别为 wodenbase（形如 8.0.46-wodenbase-1.2.1-20261230）：{}",
        info.raw
    );
    assert!(dal.is_wodenbase());
    assert!(
        info.label().starts_with("WodenBase 8."),
        "wodenbase 的版本摘要应为 `WodenBase 8.x.y`：{}",
        info.label()
    );
    let features = dal.sql_features();
    assert!(features.dml_returning, "wodenbase 应打开 RETURNING 能力");
    assert!(features.upsert_row_alias, "wodenbase 8.0.46 应支持行别名");
}

/// `INSERT / UPDATE / DELETE ... RETURNING`：写语句同一次往返拿回写后 / 被删的行。
#[test]
fn wodenbase_dml_returning_roundtrip() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(_) = connection_string() else {
        eprintln!("未设置 RCODE_WODENBASE，跳过 wodenbase RETURNING 用例");
        return;
    };
    let dal = open();
    cleanup(&dal);
    let report = dal.sync_schema().unwrap();
    assert!(
        report.created_tables.iter().any(|t| t == "rcode_wb_item"),
        "首次同步应建表：{report}"
    );

    let table = dal.table("WbTestItem").unwrap();
    let mut session = dal.open_session().unwrap();

    // 1) INSERT ... RETURNING：同一次往返拿回自增主键与写后的列
    let inserted = table
        .insert_returning(
            session.as_mut(),
            &[
                ("Code", DbValue::Text("WB-0001".into())),
                ("Amount", DbValue::Text("12.3400".into())),
            ],
            &["Id", "Code"],
        )
        .unwrap();
    assert_eq!(inserted.len(), 1, "INSERT RETURNING 应回 1 行");
    assert_eq!(cell_text(&inserted, 0, "Code"), "WB-0001");
    let id = inserted
        .rows
        .first()
        .and_then(|r| r.get_by_name("Id"))
        .and_then(DbValue::as_i64)
        .expect("RETURNING 应带回忆自增主键");
    assert!(id > 0, "自增主键应大于 0");

    // 空列集 = RETURNING *：默认值/未提供列也应在结果里
    let all = table
        .insert_returning(
            session.as_mut(),
            &[("Code", DbValue::Text("WB-0002".into()))],
            &[],
        )
        .unwrap();
    assert_eq!(all.len(), 1);
    assert!(
        all.columns.iter().any(|c| c.eq_ignore_ascii_case("Id")),
        "RETURNING * 应包含 Id 列：{:?}",
        all.columns
    );

    // 2) UPDATE ... WHERE ... RETURNING：拿回被改后的值
    let updated = table
        .update_where_returning(
            session.as_mut(),
            &[("Amount", DbValue::Text("99.9900".into()))],
            &Where::new().eq("Id", id),
            &["Id", "Amount"],
        )
        .unwrap();
    assert_eq!(updated.len(), 1, "UPDATE RETURNING 应回 1 行");
    assert_eq!(cell_text(&updated, 0, "Amount"), "99.9900");

    // 3) DELETE ... WHERE ... RETURNING：拿回被删的行
    let deleted = table
        .delete_where_returning(
            session.as_mut(),
            &Where::new().eq("Code", DbValue::Text("WB-0002".into())),
            &["Code"],
        )
        .unwrap();
    assert_eq!(deleted.len(), 1, "DELETE RETURNING 应回 1 行");
    assert_eq!(cell_text(&deleted, 0, "Code"), "WB-0002");

    // 删完只剩最初那一条
    assert_eq!(table.count(session.as_mut(), None).unwrap(), 1);

    // 4) 普通 MySQL 语法的 CRUD 在 wodenbase 上照常工作（不依赖 RETURNING）
    let id2 = table
        .insert(
            session.as_mut(),
            &[("Code", DbValue::Text("WB-0003".into()))],
        )
        .unwrap();
    assert!(id2 > 0, "普通 INSERT 应经 OK 包回写自增主键");
    let found = table.find_by_pk(session.as_mut(), &[id2.into()]).unwrap();
    assert!(found.is_some(), "按主键应能查到刚插入的行");

    cleanup(&dal);
}

/// 反向工程（`read_model`）在 wodenbase 上能读回表结构（走 `information_schema`）。
#[test]
fn wodenbase_reverse_engineering_reads_schema() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(_) = connection_string() else {
        eprintln!("未设置 RCODE_WODENBASE，跳过 wodenbase 反向工程用例");
        return;
    };
    let dal = open();
    cleanup(&dal);
    dal.sync_schema().unwrap();

    let model = dal.read_model().unwrap();
    let table = model
        .tables
        .iter()
        .find(|t| t.effective_table_name().eq_ignore_ascii_case("rcode_wb_item"))
        .expect("反向工程应读回 rcode_wb_item");
    let code = table
        .columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case("Code"))
        .expect("应读回 Code 列");
    assert_eq!(code.length, 50, "字符列长度应读回 50");
    let id = table
        .columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case("Id"))
        .expect("应读回 Id 列");
    assert!(id.identity, "Id 应被识别为自增列");
    assert!(id.primary_key, "Id 应被识别为主键列");

    cleanup(&dal);
}

/// wodenbase 扩展特性模型：向量列 + 全文 / HNSW / 部分索引。
const EXT_MODEL: &str = r#"<EntityModel><Tables>
  <Table Name="WbDoc" TableName="rcode_wb_doc">
    <Columns>
      <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
      <Column Name="Title" DataType="String" Length="100" />
      <Column Name="Body" DataType="Text" />
      <Column Name="Active" DataType="Int32" />
      <Column Name="Emb" DataType="Vector" Length="4" VectorType="FLOAT16" />
    </Columns>
    <Indexes>
      <Index Name="ix_wb_doc_body_ft" Columns="Body" Type="FullText" />
      <Index Name="ix_wb_doc_emb_hnsw" Columns="Emb" Type="HNSW" Metric="Cosine" M="8" EfConstruction="64" Quantization="sq8" />
      <Index Name="ix_wb_doc_active" Columns="Active" Where="Active = 1" />
    </Indexes>
  </Table>
</Tables></EntityModel>"#;

/// 向量列 + FULLTEXT / HNSW / 部分索引：建表建索引 → 值往返 → 反向工程。
#[test]
fn wodenbase_vector_fulltext_partial_index_live() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(conn) = connection_string() else {
        eprintln!("未设置 RCODE_WODENBASE，跳过 wodenbase 扩展特性用例");
        return;
    };
    let dal = Dal::open_with_model(&conn, EntityModel::parse(EXT_MODEL).unwrap()).unwrap();
    {
        let mut s = dal.open_session().unwrap();
        let _ = s.execute("DROP TABLE IF EXISTS rcode_wb_doc", &[]);
    }
    let report = dal.sync_schema().unwrap();
    assert!(
        report.created_tables.iter().any(|t| t == "rcode_wb_doc"),
        "首次同步应建表：{report}"
    );
    // 二次同步幂等（扩展索引已在建表时建好，不应再补）
    let again = dal.sync_schema().unwrap();
    assert!(again.added_indexes.is_empty(), "二次同步不应补索引：{again}");
    assert!(again.created_tables.is_empty());

    // information_schema：索引方法读得回来
    let mut s = dal.open_session().unwrap();
    let rows = s
        .query(
            "SELECT INDEX_NAME, INDEX_TYPE FROM information_schema.statistics \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'rcode_wb_doc' \
               AND INDEX_NAME <> 'PRIMARY' ORDER BY INDEX_NAME",
            &[],
        )
        .unwrap();
    let mut kinds: Vec<(String, String)> = rows
        .rows
        .iter()
        .map(|r| {
            (
                r.get_by_name("INDEX_NAME").map(|v| v.to_text()).unwrap_or_default(),
                r.get_by_name("INDEX_TYPE").map(|v| v.to_text()).unwrap_or_default(),
            )
        })
        .collect();
    kinds.sort();
    assert_eq!(
        kinds,
        vec![
            ("ix_wb_doc_active".to_string(), "BTREE".to_string()),
            ("ix_wb_doc_body_ft".to_string(), "FULLTEXT".to_string()),
            ("ix_wb_doc_emb_hnsw".to_string(), "HNSW".to_string()),
        ]
    );

    // 写入向量列（文本 `[x,y,z]`）并读回：驱动把原生 VECTOR 线格式解成同一文本形态
    let table = dal.table("WbDoc").unwrap();
    let id = table
        .insert(
            s.as_mut(),
            &[
                ("Title", DbValue::Text("向量".into())),
                ("Body", DbValue::Text("hello wodenbase fulltext".into())),
                ("Active", DbValue::Int(1)),
                ("Emb", DbValue::Text("[1,2,3,4]".into())),
            ],
        )
        .unwrap();
    let read = table.find_by_pk(s.as_mut(), &[id.into()]).unwrap().expect("应能读回");
    let emb = read.get_by_name("Emb").map(|v| v.to_text()).unwrap_or_default();
    assert_eq!(emb, "[1,2,3,4]", "向量列读回应为文本坐标");
    let via_fn = s
        .query(
            "SELECT VECTOR_TO_STRING(Emb) AS s FROM rcode_wb_doc WHERE Id = ?",
            &[DbValue::Int(id)],
        )
        .unwrap();
    assert_eq!(
        via_fn.rows[0].get(0).map(|v| v.to_text()).unwrap_or_default(),
        "[1,2,3,4]"
    );

    // 反向工程：向量列（维度/元素类型）与索引（方法/谓词/向量参数）都读得回
    let model = dal.read_model().unwrap();
    let t = model
        .tables
        .iter()
        .find(|t| t.effective_table_name().eq_ignore_ascii_case("rcode_wb_doc"))
        .expect("反向工程应读回 rcode_wb_doc");
    let emb_col = t
        .columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case("Emb"))
        .expect("应读回 Emb 列");
    assert_eq!(emb_col.data_type, pek_rcode::DataType::Vector);
    assert_eq!(emb_col.length, 4);
    assert_eq!(emb_col.vector_type.as_deref(), Some("FLOAT16"));

    let hnsw = t
        .indexes
        .iter()
        .find(|i| i.name.as_deref() == Some("ix_wb_doc_emb_hnsw"))
        .expect("应读回 HNSW 索引");
    assert_eq!(hnsw.method, pek_rcode::IndexMethod::Hnsw);
    assert_eq!(hnsw.metric.as_deref(), Some("COSINE"));
    assert_eq!(hnsw.m, Some(8));
    assert_eq!(hnsw.ef_construction, Some(64));
    assert_eq!(hnsw.quantization.as_deref(), Some("sq8"));

    let ft = t
        .indexes
        .iter()
        .find(|i| i.name.as_deref() == Some("ix_wb_doc_body_ft"))
        .expect("应读回 FULLTEXT 索引");
    assert_eq!(ft.method, pek_rcode::IndexMethod::FullText);

    let partial = t
        .indexes
        .iter()
        .find(|i| i.name.as_deref() == Some("ix_wb_doc_active"))
        .expect("应读回部分索引");
    assert_eq!(partial.method, pek_rcode::IndexMethod::BTree);
    assert!(
        partial.where_clause.as_deref().unwrap_or_default().contains("Active"),
        "应读回部分谓词：{:?}",
        partial.where_clause
    );

    {
        let mut s = dal.open_session().unwrap();
        let _ = s.execute("DROP TABLE IF EXISTS rcode_wb_doc", &[]);
    }
}
