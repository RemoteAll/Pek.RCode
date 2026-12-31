//! 数据库结构版本（schema version）与带版本号的迁移步骤。
//!
//! 口径（与 Zig 版 `Pek.ZCode::dal::applySchemaMigrations` 完全一致）：
//! - 结构版本记录在固定表 `__ZCodeSchemaHistory`（`Version` / `Name` / `ApplyTime`）；
//! - 消费方只声明一个**有序、只追加**的 `SchemaMigration` 数组，库负责只跑 `version > 当前记录` 的步骤；
//! - 失败即停（不记录该版本，下次重试）；并发插入冲突视为「目标已达成」；
//! - **可累积**：以后加结构变更就追加更大 version，老库会从当前版本逐级补上。
//!
//! 另提供 [`Dal::upgrade_string_columns`]：把存量库里**大文本**的 `String` 列缩窄成模型生效长度
//! （`String` 未声明 Length → XCode 默认 50），可作为一个迁移步骤使用。

use crate::dal::Dal;
use crate::dialect::DatabaseKind;
use crate::error::Result;
use crate::model::IndexMeta;
use crate::session::SqlSession;
use crate::types::DataType;

/// 结构版本记录表（固定名，业务不要占用）。
pub const HISTORY_TABLE: &str = "__ZCodeSchemaHistory";

/// 一条结构迁移（版本号严格递增、只追加，不要改历史步骤的 version）。
pub struct SchemaMigration {
    /// 版本号（从 1 开始）
    pub version: i32,
    /// 说明（写进历史表，便于运维核对）
    pub name: &'static str,
    /// 执行体（必须尽量幂等：上次失败会重跑）
    pub apply: fn(&Dal, &mut dyn SqlSession) -> Result<()>,
}

/// 本次实际执行的迁移。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedMigration {
    /// 版本号
    pub version: i32,
    /// 说明
    pub name: &'static str,
}

/// 字段升级结果状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnUpgradeStatus {
    /// 已由大文本缩窄成 `varchar(n)`
    Upgraded,
    /// 数据里有超过目标长度的值 → 不缩（避免截断），需先清理数据
    SkippedTooLong,
    /// 执行失败（索引已按原定义恢复）
    Failed,
}

/// 字段升级的逐列结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnUpgrade {
    /// 表名（实体名）
    pub table: String,
    /// 列名
    pub column: String,
    /// 升级前的库类型
    pub from_type: String,
    /// 目标类型
    pub to_type: String,
    /// 升级前该列的最大字符长度（无行时为 `None`）
    pub max_len: Option<i64>,
    /// 结果
    pub status: ColumnUpgradeStatus,
    /// 失败原因（成功/跳过时为空）
    pub message: String,
}

impl Dal {
    /// 执行带版本号的结构迁移（幂等、只跑增量、记录历史）。
    pub fn apply_schema_migrations(
        &self,
        steps: &[SchemaMigration],
    ) -> Result<Vec<AppliedMigration>> {
        let mut session = self.open_session()?;
        let s = &mut *session;
        self.ensure_history(s)?;
        let current = self.schema_version_with(s)?;

        let mut applied = Vec::new();
        for step in steps {
            if step.version <= current {
                continue;
            }
            (step.apply)(self, s)?;
            self.record_version(s, step)?;
            applied.push(AppliedMigration {
                version: step.version,
                name: step.name,
            });
        }
        Ok(applied)
    }

    /// 当前结构版本（无记录 = 0）。
    pub fn schema_version(&self) -> Result<i32> {
        let mut session = self.open_session()?;
        self.ensure_history(&mut *session)?;
        self.schema_version_with(&mut *session)
    }

    /// 把存量库里**大文本**的 `String` 列缩窄成模型生效长度。
    ///
    /// 非破坏性：不删列、不动可空性、不动无关索引；数据超长的列不缩（记为 `SkippedTooLong`）。
    /// 缩窄前会先删掉该列上的索引（前缀索引 `col(191)` 会让 MODIFY 报 1089），改完按**原定义**重建。
    pub fn upgrade_string_columns(&self) -> Result<Vec<ColumnUpgrade>> {
        let kind = self.kind();
        if kind == DatabaseKind::Sqlite {
            return Ok(Vec::new()); // 无长度语义
        }
        let mut session = self.open_session()?;
        let s = &mut *session;
        let actual = self.read_tables(s)?;

        let mut out = Vec::new();
        let Some(model) = self.model() else {
            return Ok(Vec::new());
        };
        for table in &model.tables {
            if table.is_view {
                continue;
            }
            let Some(actual_table) = actual
                .iter()
                .find(|t| t.effective_table_name() == table.effective_table_name())
            else {
                continue;
            };
            for col in &table.columns {
                if col.data_type != DataType::String {
                    continue;
                }
                let target = col.effective_length();
                if target <= 0 {
                    continue; // 显式 Text
                }
                let col_name = table.effective_column_name(col);
                let Some(actual_col) = actual_table.column(&col_name) else {
                    continue;
                };
                if !is_textual_type(actual_col.raw_type.as_deref().unwrap_or("")) {
                    continue; // 已是 varchar(n)
                }

                let to_type = kind.field_type(col);
                let max_len = match max_char_len(s, kind, table.effective_table_name(), &col_name) {
                    Ok(v) => v,
                    Err(e) => {
                        out.push(ColumnUpgrade {
                            table: table.name.clone(),
                            column: col_name.to_string(),
                            from_type: actual_col.raw_type.clone().unwrap_or_default(),
                            to_type,
                            max_len: None,
                            status: ColumnUpgradeStatus::Failed,
                            message: e.to_string(),
                        });
                        continue;
                    }
                };
                if let Some(m) = max_len {
                    if m > i64::from(target) {
                        out.push(ColumnUpgrade {
                            table: table.name.clone(),
                            column: col_name.to_string(),
                            from_type: actual_col.raw_type.clone().unwrap_or_default(),
                            to_type,
                            max_len,
                            status: ColumnUpgradeStatus::SkippedTooLong,
                            message: String::new(),
                        });
                        continue;
                    }
                }

                // 1) 先删掉该列上的索引（记录定义以便重建）
                let mut dropped = Vec::new();
                if let Ok(indexes) = crate::catalog::read_indexes(s, kind, table.effective_table_name()) {
                    for e in indexes {
                        if !e
                            .columns
                            .iter()
                            .any(|c| c.eq_ignore_ascii_case(&col_name))
                        {
                            continue;
                        }
                        if let Some(sql) = kind.drop_index_sql(&e.name, Some(table.effective_table_name())) {
                            if let Err(err) =
                                self.execute_ddl_compat(s, &sql, Some(table.effective_table_name()))
                            {
                                eprintln!("[upgrade] 删索引失败：{}.{}（{err}）", table.name, e.name);
                                continue;
                            }
                            dropped.push(e);
                        }
                    }
                }

                // 2) 改列
                let mut ok = true;
                let mut message = String::new();
                match kind.alter_column_sql(table, col) {
                    Some(sql) => {
                        if let Err(e) =
                            self.execute_ddl_compat(s, &sql, Some(table.effective_table_name()))
                        {
                            ok = false;
                            message = e.to_string();
                            eprintln!(
                                "[upgrade] 缩窄失败：{}.{col_name}\n  SQL: {sql}\n  错误: {e}",
                                table.name
                            );
                        }
                    }
                    None => {
                        ok = false;
                        message = "方言不支持改列".to_string();
                    }
                }

                // 3) 按原定义重建索引
                for e in dropped {
                    let idx = IndexMeta {
                        name: Some(e.name.clone()),
                        columns: e.columns.clone(),
                        unique: e.unique,
                        expression: None,
                        ..Default::default()
                    };
                    if let Some(sql) = kind.create_index_sql(table, &idx) {
                        if let Err(err) =
                            self.execute_ddl_compat(s, &sql, Some(table.effective_table_name()))
                        {
                            eprintln!(
                                "[upgrade] 重建索引失败：{}.{}（{err}）\n  SQL: {sql}",
                                table.name, e.name
                            );
                        }
                    }
                }

                out.push(ColumnUpgrade {
                    table: table.name.clone(),
                    column: col_name.to_string(),
                    from_type: actual_col.raw_type.clone().unwrap_or_default(),
                    to_type,
                    max_len,
                    status: if ok {
                        ColumnUpgradeStatus::Upgraded
                    } else {
                        ColumnUpgradeStatus::Failed
                    },
                    message,
                });
            }
        }
        Ok(out)
    }

    /// 执行一条 DDL，并做两类 MySQL 兼容降级（**共用一份实现，别各写一套**）：
    /// - **1089**（索引前缀超过列定义）→ 去掉 `(191)` 重试一次；
    /// - **1071**（索引键超过行格式上限 767 字节）→ 把表改成 `ROW_FORMAT=DYNAMIC` 再重试一次
    ///   （`table_name` 为 `None` 时定位不到表，按原错误返回）。
    ///
    /// # 参数
    /// - `session`：执行 DDL 的会话
    /// - `sql`：待执行 DDL
    /// - `table_name`：物理表名（1071 自愈需要）
    pub(crate) fn execute_ddl_compat(
        &self,
        session: &mut dyn SqlSession,
        sql: &str,
        table_name: Option<&str>,
    ) -> Result<()> {
        match session.execute_ddl(sql) {
            Ok(_) => Ok(()),
            Err(e) => {
                if self.kind() != DatabaseKind::MySql {
                    return Err(e);
                }
                if crate::dal::is_prefix_key_too_long(&e) {
                    let fallback = crate::dal::strip_mysql_index_prefix(sql);
                    if fallback != sql {
                        session.execute_ddl(&fallback)?;
                        return Ok(());
                    }
                }
                if let Some(t) = table_name
                    && crate::dal::is_key_length_exceeded(&e)
                    && crate::dal::relax_row_format_on(self.kind(), session, t)
                {
                    session.execute_ddl(sql)?;
                    return Ok(());
                }
                Err(e)
            }
        }
    }

    fn ensure_history(&self, session: &mut dyn SqlSession) -> Result<()> {
        if session.table_exists(HISTORY_TABLE)? {
            return Ok(());
        }
        let k = self.kind();
        let sql = format!(
            "CREATE TABLE {} ({} INT NOT NULL PRIMARY KEY, {} VARCHAR(200), {} VARCHAR(30))",
            k.quote(HISTORY_TABLE),
            k.quote("Version"),
            k.quote("Name"),
            k.quote("ApplyTime")
        );
        session.execute_ddl(&sql).map(|_| ())
    }

    fn schema_version_with(&self, session: &mut dyn SqlSession) -> Result<i32> {
        let k = self.kind();
        let sql = format!("SELECT MAX({}) FROM {}", k.quote("Version"), k.quote(HISTORY_TABLE));
        let rs = session.query(&sql, &[])?;
        let v = rs
            .rows
            .first()
            .and_then(|r| r.values().first())
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        Ok(v as i32)
    }

    fn record_version(&self, session: &mut dyn SqlSession, step: &SchemaMigration) -> Result<()> {
        let k = self.kind();
        let name = step.name.replace('\'', "''");
        let stamp = chrono::Utc::now().timestamp();
        let sql = format!(
            "INSERT INTO {} ({}, {}, {}) VALUES ({}, '{}', '{}')",
            k.quote(HISTORY_TABLE),
            k.quote("Version"),
            k.quote("Name"),
            k.quote("ApplyTime"),
            step.version,
            name,
            stamp
        );
        session.execute(&sql, &[]).map(|_| ())
    }
}

/// 库类型是否「大文本」（需要缩窄成 varchar）。
fn is_textual_type(raw: &str) -> bool {
    let s = raw.trim().to_ascii_lowercase();
    s.contains("text")
        || s.contains("clob")
        || s.starts_with("nvarchar(max)")
        || s.starts_with("varchar(max)")
}

/// 读某列当前数据的最大字符长度（无行 → `None`）。
fn max_char_len(
    session: &mut dyn SqlSession,
    kind: DatabaseKind,
    table: &str,
    column: &str,
) -> Result<Option<i64>> {
    let len_fn = match kind {
        DatabaseKind::SqlServer => "LEN",
        DatabaseKind::Oracle | DatabaseKind::DaMeng | DatabaseKind::Db2 => "LENGTH",
        _ => "CHAR_LENGTH",
    };
    let sql = format!(
        "SELECT MAX({len_fn}({})) FROM {}",
        kind.quote(column),
        kind.quote(table)
    );
    let rs = session.query(&sql, &[])?;
    Ok(rs
        .rows
        .first()
        .and_then(|r| r.values().first())
        .and_then(|v| v.as_i64()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EntityModel;

    fn steps() -> [SchemaMigration; 2] {
        fn v1(dal: &Dal, s: &mut dyn SqlSession) -> Result<()> {
            let sql = format!(
                "CREATE TABLE IF NOT EXISTS {} (\"Id\" INT PRIMARY KEY)",
                dal.kind().quote("M1")
            );
            s.execute_ddl(&sql).map(|_| ())
        }
        fn v2(dal: &Dal, s: &mut dyn SqlSession) -> Result<()> {
            let sql = format!(
                "CREATE TABLE IF NOT EXISTS {} (\"Id\" INT PRIMARY KEY)",
                dal.kind().quote("M2")
            );
            s.execute_ddl(&sql).map(|_| ())
        }
        [
            SchemaMigration { version: 1, name: "v1", apply: v1 },
            SchemaMigration { version: 2, name: "v2", apply: v2 },
        ]
    }

    #[test]
    fn schema_migrations_are_incremental_and_idempotent() {
        let stamp = chrono::Local::now()
            .format("%H%M%S%.6f")
            .to_string()
            .replace('.', "");
        let dir = std::env::temp_dir().join(format!("rcode-mig-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("mig.db");
        let model = EntityModel::parse("<EntityModel><Tables/></EntityModel>").unwrap();
        let dal = Dal::open_with_model(
            &format!("Data Source={};Provider=SQLite", db.display()),
            model,
        )
        .unwrap();

        let st = steps();
        let first = dal.apply_schema_migrations(&st).unwrap();
        assert_eq!(first.len(), 2, "{first:?}");
        assert_eq!(dal.schema_version().unwrap(), 2);

        // 幂等：再跑不执行
        assert!(dal.apply_schema_migrations(&st).unwrap().is_empty());

        // 模拟老库只到 v1：删掉 v2 记录后只补 v2
        let mut s = dal.open_session().unwrap();
        s.execute(
            &format!(
                "DELETE FROM {} WHERE {} = 2",
                dal.kind().quote(HISTORY_TABLE),
                dal.kind().quote("Version")
            ),
            &[],
        )
        .unwrap();
        drop(s);
        let third = dal.apply_schema_migrations(&st).unwrap();
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].version, 2);

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn textual_type_detection() {
        assert!(is_textual_type("longtext"));
        assert!(is_textual_type("text"));
        assert!(is_textual_type("nvarchar(max)"));
        assert!(is_textual_type("CLOB"));
        assert!(!is_textual_type("varchar(50)"));
        assert!(!is_textual_type("nvarchar(200)"));
    }
}
