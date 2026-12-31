//! ORM 端到端写入基准（SurrealDB）：验证「ORM 层到底吃掉多少 + 并行批量插入到底快多少」。
//!
//! 为什么要有这一条：python 脚本里 bench 的数字受客户端影响（WS 帧 mask、JSON 序列化都在
//! python 里），不能代表 RCode 驱动/ORM 的真实吞吐。这里用真正的 `TableRef::insert_batch`
//! 端到端跑，并对比：
//! - `PoolMaxSize=1` → 池里只剩 1 条连接 → 并行路径自动退回串行（对照组，同一条代码路径）；
//! - 默认池（`PoolMaxSize=64`）→ 走 `try_parallel_native_insert`（4 worker）。
//!
//! 用法（需真库，默认 `#[ignore]`）：
//!
//! ```powershell
//! $env:RCODE_SURREAL = "Server=127.0.0.1;Port=47801;Namespace=rcode;Database=rcode_test;Uid=root;Pwd=root;Provider=SurrealDB"
//! cargo test --release --no-default-features --features "driver-mysql,tls-native,database,driver-surreal" `
//!     --test bench_insert_live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! 口径：20000 行 4 列；每轮先 `REMOVE TABLE` 再 `sync_schema` 重建；计时只包 `insert_batch`
//! （行数据在计时外预生成）；每轮写后校验库里行数；预热 1 轮后重复 5 轮，报中位/最小/最大。

use pek_rcode::{Dal, DatabaseKind, DbValue, EntityModel};
use std::time::Instant;

/// 专用基准表
const MODEL: &str = r#"<EntityModel><Tables>
  <Table Name="BenchItem" TableName="rcode_bench_item" Description="ORM 端到端写入基准">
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

const TOTAL: usize = 20_000;
const BATCH: usize = 500;
const WARMUP: usize = 1;
const REPEATS: usize = 5;

fn conn() -> Option<String> {
    std::env::var("RCODE_SURREAL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn wb_conn() -> Option<String> {
    std::env::var("RCODE_WODENBASE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn open(base: &str, pool_max: usize) -> Dal {
    let raw = format!("{base};PoolMaxSize={pool_max}");
    Dal::open_with_model(&raw, EntityModel::parse(MODEL).unwrap()).unwrap()
}

fn rows() -> Vec<Vec<(&'static str, DbValue)>> {
    let when = chrono::NaiveDate::from_ymd_opt(2026, 12, 31)
        .unwrap()
        .and_hms_opt(10, 0, 0)
        .unwrap();
    (0..TOTAL)
        .map(|i| {
            vec![
                ("Code", DbValue::Text(format!("BENCH-{i:06}"))),
                ("Amount", DbValue::Decimal("12.5".parse().unwrap())),
                ("CreateTime", DbValue::DateTime(when)),
                ("Flag", DbValue::Bool(i % 2 == 0)),
            ]
        })
        .collect()
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

fn run_case(
    label: &str,
    base: &str,
    pool_max: usize,
    rows: &[Vec<(&'static str, DbValue)>],
    batch: Option<usize>,
) {
    let dal = open(base, pool_max);
    let surreal = dal.kind() == DatabaseKind::SurrealDb;
    let drop_sql = if surreal {
        "REMOVE TABLE IF EXISTS rcode_bench_item"
    } else {
        "DROP TABLE IF EXISTS rcode_bench_item"
    };
    let mut rates: Vec<f64> = Vec::new();
    let mut walls: Vec<f64> = Vec::new();
    for round in 0..(WARMUP + REPEATS) {
        if let Ok(mut s) = dal.open_session() {
            let _ = s.execute(drop_sql, &[]);
        }
        dal.sync_schema().unwrap();
        let table = dal.table("BenchItem").unwrap();
        let mut session = dal.open_session().unwrap();
        let t0 = Instant::now();
        let affected = table.insert_batch(session.as_mut(), rows, batch).unwrap();
        let dt = t0.elapsed();
        let count = table.count(session.as_mut(), None).unwrap();
        assert_eq!(affected as usize, TOTAL, "{label}: 影响行数应为 {TOTAL}");
        assert_eq!(count as usize, TOTAL, "{label}: 库里应真有 {TOTAL} 行（实得 {count}）");
        let secs = dt.as_secs_f64();
        let rate = TOTAL as f64 / secs;
        println!(
            "  [{label}] 第{round}轮 {:8.1} ms  {rate:9.0} 行/秒",
            secs * 1000.0
        );
        if round >= WARMUP {
            rates.push(rate);
            walls.push(secs * 1000.0);
        }
    }
    let med = median(rates.clone());
    let lo = rates.iter().cloned().fold(f64::INFINITY, f64::min);
    let hi = rates.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    // 池统计要在跑完后读（池是懒初始化的，开跑前读会拿到 Default 的 0/0）
    let stats = dal.pool_stats();
    println!(
        "== {label}（PoolMaxSize={pool_max}，池 max={} live={}）：中位 {med:.0} 行/秒  最小 {lo:.0}  最大 {hi:.0}  中位耗时 {:.1} ms",
        stats.max,
        stats.live,
        median(walls)
    );
}

#[test]
#[ignore = "需要真库（RCODE_SURREAL），手动 --ignored 跑"]
fn bench_orm_insert_surreal() {
    let Some(base) = conn() else {
        eprintln!("未设置 RCODE_SURREAL，跳过");
        return;
    };
    println!("ORM 端到端写入基准：{TOTAL} 行 4 列，批 {BATCH}，预热 {WARMUP} + 重复 {REPEATS} 轮");
    let rows = rows();

    // 对照组：池上限 1 → try_parallel_native_insert 拿不到第二条连接 → 退回串行
    run_case("串行（PoolMaxSize=1 → 1 连接）", &base, 1, &rows, Some(BATCH));
    // 半开：池上限 5 → 自己占 1 条，worker 只能拿 4 条
    run_case("并行 4 worker（PoolMaxSize=5）", &base, 5, &rows, Some(BATCH));
    // 默认大池 → 上限 8 worker
    run_case("并行 8 worker（PoolMaxSize=64）", &base, 64, &rows, Some(BATCH));

    if let Ok(mut s) = open(&base, 64).open_session() {
        let _ = s.execute("REMOVE TABLE IF EXISTS rcode_bench_item", &[]);
    }
}

/// wodenbase 的 ORM 端到端基准（MySQL 协议；对比 `bench_wodenbase.py` 的 python 裸 SQL 288k 行/秒，
/// 看 ORM 层（参数绑定 + `INSERT … VALUES` 拼装）到底吃掉多少）。
#[test]
#[ignore = "需要真库（RCODE_WODENBASE），手动 --ignored 跑"]
fn bench_orm_insert_wodenbase() {
    let Some(base) = wb_conn() else {
        eprintln!("未设置 RCODE_WODENBASE，跳过");
        return;
    };
    println!("wodenbase ORM 端到端写入基准：{TOTAL} 行 4 列，预热 {WARMUP} + 重复 {REPEATS} 轮");
    let rows = rows();
    // 默认批大小（wodenbase 走 WODENBASE_INSERT_BATCH_SIZE = 2000）
    run_case("wodenbase 默认批（2000）", &base, 64, &rows, None);
    // 对照：批 500
    run_case("wodenbase 批 500", &base, 64, &rows, Some(500));
    // 对照：同样的数据用**字面量 SQL** 直接 session.execute（不经 ORM 的参数绑定），
    // 与 `bench_wodenbase.py`（288k 行/秒）同口径 → 看差多少在「参数绑定」上
    literal_case(&base, &rows);

    if let Ok(mut s) = open(&base, 64).open_session() {
        let _ = s.execute("DROP TABLE IF EXISTS rcode_bench_item", &[]);
    }
}

/// wodenbase 的字面量 SQL 对照（批 2000）：SQL 文本在计时外拼好，计时只含 execute。
fn literal_case(base: &str, rows: &[Vec<(&'static str, DbValue)>]) {
    let dal = open(base, 64);
    if let Ok(mut s) = dal.open_session() {
        let _ = s.execute("DROP TABLE IF EXISTS rcode_bench_item", &[]);
    }
    dal.sync_schema().unwrap();
    let mut session = dal.open_session().unwrap();

    // 预生成 SQL（每 2000 行一条）
    let mut stmts: Vec<String> = Vec::new();
    for chunk in rows.chunks(2000) {
        let mut values = String::new();
        for (i, row) in chunk.iter().enumerate() {
            if i > 0 {
                values.push(',');
            }
            let code = row
                .iter()
                .find(|(n, _)| *n == "Code")
                .map(|(_, v)| v.to_text())
                .unwrap_or_default();
            let amount = row
                .iter()
                .find(|(n, _)| *n == "Amount")
                .map(|(_, v)| v.to_text())
                .unwrap_or_default();
            let when = row
                .iter()
                .find(|(n, _)| *n == "CreateTime")
                .map(|(_, v)| v.to_text())
                .unwrap_or_default();
            let flag = row
                .iter()
                .find(|(n, _)| *n == "Flag")
                .map(|(_, v)| v.to_text())
                .unwrap_or_default();
            values.push_str(&format!(
                "('{code}',{amount},'{when}',{flag})"
            ));
        }
        stmts.push(format!(
            "INSERT INTO rcode_bench_item (Code,Amount,CreateTime,Flag) VALUES {values}"
        ));
    }

    let mut rates = Vec::new();
    for round in 0..(WARMUP + REPEATS) {
        if let Ok(mut s) = dal.open_session() {
            let _ = s.execute("DROP TABLE IF EXISTS rcode_bench_item", &[]);
        }
        dal.sync_schema().unwrap();
        let mut session = dal.open_session().unwrap();
        let t0 = Instant::now();
        for stmt in &stmts {
            session.execute(stmt, &[]).unwrap();
        }
        let dt = t0.elapsed();
        let table = dal.table("BenchItem").unwrap();
        let count = table.count(session.as_mut(), None).unwrap();
        assert_eq!(count as usize, TOTAL, "字面量 SQL：库里应真有 {TOTAL} 行");
        let rate = TOTAL as f64 / dt.as_secs_f64();
        println!("  [wodenbase 字面量SQL 批2000] 第{round}轮 {:8.1} ms  {rate:9.0} 行/秒", dt.as_secs_f64() * 1000.0);
        if round >= WARMUP {
            rates.push(rate);
        }
    }
    println!("== wodenbase 字面量SQL 批2000：中位 {:.0} 行/秒", median(rates));
}
