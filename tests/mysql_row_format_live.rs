//! **MySQL 实机验证**：`COMPACT` 行格式的索引键上限（767 字节）导致 `ERROR 1071` 时，
//! `sync_schema` 应**自动**把表改成 `ROW_FORMAT=DYNAMIC` 再建索引，而不是留一条「待人工处理」。
//!
//! 现场来源（2026-12-08）：`ProductTopic` 的唯一索引 `(ProductId, Topic)`，
//! `Topic varchar(200)` utf8mb4 = 800 字节，叠加 `ProductId int` 4 字节 = 804 > 767，
//! 老库（`COMPACT`）上建索引直接失败，面板「运维诊断」把它列成待人工项。
//!
//! 需要本机 MySQL（默认绿色版实例），手动执行：
//!
//! ```powershell
//! # 先建库（示例：本机绿色版 3306→33306）
//! mysql -h 127.0.0.1 -P 33306 -u root --skip-password -e "CREATE DATABASE IF NOT EXISTS hlk_rcode_rowfmt"
//! $env:RCODE_MYSQL_URL = "Server=127.0.0.1;Port=33306;Database=hlk_rcode_rowfmt;Uid=root;Pwd=;Provider=MySQL"
//! cargo test --features driver-mysql --test mysql_row_format_live -- --ignored --nocapture
//! ```
//!
//! 为什么要实机用例：`is_key_length_exceeded` 与「改行格式再重试」的判定都能用单测覆盖，
//! 但「MySQL 真的会因为 COMPACT 报 1071」「ALTER ROW_FORMAT 后真的能建出索引」只有真库能证明
//! （用户口径：不能猜）。

#![cfg(feature = "driver-mysql")]

use pek_rcode::{Dal, EntityModel};

/// 表名/列与线上 `ProductTopic` 同形：`ProductId int` + `Topic varchar(200)` + 唯一索引。
const TABLE: &str = "Hlk_RowFmtIndexTest";

const MODEL: &str = r#"<EntityModel><Tables><Table Name="RowFmt" TableName="Hlk_RowFmtIndexTest">
  <Columns>
    <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
    <Column Name="ProductId" DataType="Int32" Nullable="True" />
    <Column Name="Topic" DataType="String" Length="200" Nullable="True" />
  </Columns>
  <Indexes>
    <Index Columns="ProductId,Topic" Unique="True" />
  </Indexes>
</Table></Tables></EntityModel>"#;

/// 默认连接串（本机绿色版；可用 `RCODE_MYSQL_URL` 覆盖）。
fn conn() -> String {
    std::env::var("RCODE_MYSQL_URL").unwrap_or_else(|_| {
        "Server=127.0.0.1;Port=33306;Database=hlk_rcode_rowfmt;Uid=root;Pwd=;Provider=MySQL"
            .to_string()
    })
}

/// 取一列文本：`information_schema` 部分列是 binary charset，驱动回来是 `Blob`。
fn cell(row: &pek_rcode::DbRow, name: &str) -> String {
    match row.get_by_name(name) {
        Some(pek_rcode::DbValue::Text(s)) => s.clone(),
        Some(pek_rcode::DbValue::Blob(bytes)) => String::from_utf8_lossy(bytes).to_string(),
        _ => String::new(),
    }
}

#[test]
#[ignore = "需要本机 MySQL 实例（RCODE_MYSQL_URL）；手动执行"]
fn mysql_auto_relaxes_row_format_for_long_index_key() {
    let conn = conn();

    // ① 造一张 COMPACT 行格式的老式表（没有唯一索引）——复现线上那种「老库」形态
    {
        let dal = Dal::open(&conn).expect("连接 MySQL 失败");
        let mut session = dal.open_session().expect("打开会话失败");
        session
            .execute(&format!("DROP TABLE IF EXISTS {TABLE}"), &[])
            .expect("删表失败");
        session
            .execute(
                &format!(
                    "CREATE TABLE {TABLE} (\
                       Id int NOT NULL AUTO_INCREMENT PRIMARY KEY, \
                       ProductId int NULL, \
                       Topic varchar(200) NULL) \
                     ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 ROW_FORMAT=COMPACT"
                ),
                &[],
            )
            .expect("建 COMPACT 表失败");
        drop(session);
        dal.clear_pool();
    }

    // ② 按模型同步：应命中 1071 → 自动把行格式改成 DYNAMIC → 重试建索引成功
    let dal = Dal::open_with_model(&conn, EntityModel::parse(MODEL).unwrap()).expect("打开失败");
    let report = dal.sync_schema().expect("同步结构失败");
    println!("report = {report}");
    assert!(
        report.added_indexes.iter().any(|(_, i)| i.contains("ProductId")),
        "应已自动补上唯一索引（而不是留一条待人工项）：{report:?}"
    );
    assert!(
        !report.notes.iter().any(|n| n.contains("1071")),
        "1071 不应再出现在待人工项里：{report:?}"
    );

    // ③ 库端核对：索引真的在，且行格式已经被改成 DYNAMIC
    let mut session = dal.open_session().expect("打开会话失败");
    let rs = session
        .query(
            &format!(
                "select ROW_FORMAT from information_schema.TABLES \
                 where TABLE_SCHEMA = DATABASE() and TABLE_NAME = '{TABLE}'"
            ),
            &[],
        )
        .expect("查行格式失败");
    let row_format = rs
        .first()
        .map(|r| cell(r, "ROW_FORMAT").to_ascii_lowercase())
        .unwrap_or_default();
    println!("ROW_FORMAT = {row_format}");
    assert_eq!(row_format, "dynamic", "行格式应已自动改为 DYNAMIC");

    let rs = session
        .query(
            &format!(
                "select COUNT(*) as c from information_schema.STATISTICS \
                 where TABLE_SCHEMA = DATABASE() and TABLE_NAME = '{TABLE}' and COLUMN_NAME = 'Topic'"
            ),
            &[],
        )
        .expect("查索引失败");
    let count = rs
        .first()
        .map(|r| match r.get_by_name("c") {
            Some(pek_rcode::DbValue::Int(i)) => *i,
            _ => 0,
        })
        .unwrap_or(0);
    assert!(count > 0, "涉及 Topic 的索引应已存在");

    // ④ 唯一性真的生效（语义没被前缀索引之类的降级偷换）
    session
        .execute(
            &format!("insert into {TABLE} (ProductId, Topic) values (1, 'a/b')"),
            &[],
        )
        .expect("首次写入失败");
    let dup = session.execute(
        &format!("insert into {TABLE} (ProductId, Topic) values (1, 'a/b')"),
        &[],
    );
    assert!(dup.is_err(), "唯一索引必须真的拦得住重复值");
}
