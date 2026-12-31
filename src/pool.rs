//! 会话连接池（对应 DH.NCode 的 `Common/ConnectionPool.cs`）。
//!
//! 语义对齐 C#：按连接串（每个 [`crate::dal::Dal`]）共享；空闲超时（默认 30 秒）后丢弃；
//! **连接总数上限默认 [`DEFAULT_MAX_CONNECTIONS`]（借出 + 空闲）**；最小连接数默认 CPU 核数（2–8）。
//!
//! 与 C# 的差异（机制差异，非功能缺失）：
//! - C# 由后台定时器清理空闲连接；Rust 版在**借用/归还时顺带清理**，不引入后台线程
//! - C# 的 `Min` 由后台预热；Rust 版**按需创建**（不预建空连接），`min` 仅作配置对齐
//! - **连接级**出错的会话与未结束事务的会话，归还时直接关闭，避免污染池；
//!   业务/语句级错误（重复键、语法、MySQL 1461 等）**不再**丢弃连接（2026-12-24，
//!   旧行为会把每条报错连接判坏丢弃 → 重开新连接重新 prepare → 连接/预处理语句风暴）
//! - **`options.max` 是连接总数上限（不是只限空闲）**：2026-12-24 现场 MySQL 报
//!   `ERROR 1461 Can't create more than max_prepared_stmt_count`（默认 16382）——
//!   旧实现高并发突发时 `checkout` 无上限建连，每连接又缓存最多 256 条预处理语句，
//!   几十条连接就能打满全局上限。现满池时等待空位（超时报明确错误），绝不无限建连。
//! - **最长寿命 [`PoolOptions::max_lifetime`]**：超过寿命（借出+空闲合计）的会话不复用，
//!   丢弃重建（对 MySQL `wait_timeout` / NAT / LB 静默断连的兜底）
//! - **借出前存活校验**：空闲超过 [`PoolOptions::validate_after_idle`] 的会话先 `ping` 一次，
//!   失败就丢弃重建（不把错误抛给调用方）
//! - **泄漏检测**：借出超过 [`PoolOptions::leak_threshold`] 仍未归还 → `dhrust::logs::warn!` 告警一次
//!   （同一笔借出只报一次），并累计到 [`PoolStats::leaked`]

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::dialect::DatabaseKind;
use crate::error::Result;
use crate::session::{RowSet, SqlSession};
use crate::value::DbValue;

/// 取锁（被投毒时恢复内部数据，与 cache 模块约定一致）。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// 单 Dal 连接总数默认上限（借出中 + 空闲）。
///
/// 为什么不是 1000：MySQL 的 `max_prepared_stmt_count` 默认 16382，而每条连接最多缓存
/// `DEFAULT_STMT_CACHE_SIZE`（256）条预处理语句 → 约 64 条满缓存连接就撞上限
/// （ERROR 1461）。64 条已远高于常规业务并发需求（单次查询毫秒级，64 × 1000 次/秒）。
pub const DEFAULT_MAX_CONNECTIONS: usize = 64;

/// 池满时等待空位的上限；超时返回明确错误（不无限阻塞，也不无限建连）。
const POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// 连接最长寿命（默认 30 分钟）：借出+空闲合计超过后丢弃重建，不复用。
///
/// 为什么需要：MySQL `wait_timeout`（默认 8 小时但常被调小）、中间 NAT / 防火墙 /
/// 负载均衡会静默断掉空闲长连接；池里留着「以为活着」的会话，用到时才发现断连。
/// 与 [`DEFAULT_VALIDATE_AFTER_IDLE`] 的 ping 互补：ping 靠主动探测，寿命是兜底上限。
pub const DEFAULT_MAX_LIFETIME: Duration = Duration::from_secs(30 * 60);

/// 空闲超过该时长的会话，借出前先做一次存活校验（`ping`）；`0` = 不校验。
///
/// 为什么不是每次借出都 ping：热路径借出间隔通常是毫秒级，每次都 ping 会白白多一次
/// 往返（QPS 越高开销越大）；空闲 1 秒以上的会话才有被中间设备掐断的风险。
pub const DEFAULT_VALIDATE_AFTER_IDLE: Duration = Duration::from_secs(1);

/// 借出超过该时长仍未归还 → 判定疑似泄漏并告警；`0` = 关闭泄漏检测。
///
/// 60 秒对常规业务查询/事务是极大的余量（正常毫秒~秒级）；超过它基本是
/// 长事务、在锁内做 IO 或忘了归还（`PooledSession` 未 drop）。
pub const DEFAULT_LEAK_THRESHOLD: Duration = Duration::from_secs(60);

/// 池配置（缺省值对齐 C# `ConnectionPool` 字段：Min=CPU(2–8)、空闲 30s）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolOptions {
    /// 最小连接数（对齐 C# 配置；本实现按需创建，不预建连接）
    pub min: usize,
    /// **连接总数上限**（借出中 + 空闲）；`0` = 不限制，且不缓存空闲会话（归还即关闭）。
    ///
    /// 2026-12-24 起它是真正封顶（旧语义只是「空闲上限」，活跃连接不限）。
    pub max: usize,
    /// 空闲超时（超过后丢弃，下次使用重新创建）
    pub idle_time: Duration,
    /// 连接最长寿命（借出+空闲合计；`0` = 不限）。默认 [`DEFAULT_MAX_LIFETIME`]。
    pub max_lifetime: Duration,
    /// 空闲超过该时长则借出前先 `ping` 一次（`0` = 不校验）。默认 [`DEFAULT_VALIDATE_AFTER_IDLE`]。
    pub validate_after_idle: Duration,
    /// 借出超过该时长未归还 → 判定疑似泄漏并 `dhrust::logs::warn!`（`0` = 关闭）。
    /// 默认 [`DEFAULT_LEAK_THRESHOLD`]。
    pub leak_threshold: Duration,
}

impl Default for PoolOptions {
    /// 缺省配置。
    /// <returns>池配置</returns>
    fn default() -> Self {
        let cpu = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(2, 8);
        Self {
            min: cpu,
            max: DEFAULT_MAX_CONNECTIONS,
            idle_time: Duration::from_secs(30),
            max_lifetime: DEFAULT_MAX_LIFETIME,
            validate_after_idle: DEFAULT_VALIDATE_AFTER_IDLE,
            leak_threshold: DEFAULT_LEAK_THRESHOLD,
        }
    }
}

/// 池统计（用于诊断与测试）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// 累计创建的会话数
    pub created: u64,
    /// 累计复用的会话数
    pub reused: u64,
    /// 累计丢弃的会话数（过期/损坏/未结束事务/超限/寿命到期/存活校验失败）
    pub discarded: u64,
    /// 当前活连接数（借出中 + 空闲）
    pub live: usize,
    /// 当前空闲连接数
    pub idle: usize,
    /// 连接总数上限（`0` = 不限）
    pub max: usize,
    /// 累计检测到的疑似泄漏（借出超过 `leak_threshold` 未归还）次数
    pub leaked: u64,
}

/// 会话工厂：创建新会话（由 `Dal` 注入，内部逐驱动分发）。
pub(crate) type SessionFactory = Arc<dyn Fn() -> Result<Box<dyn SqlSession>> + Send + Sync>;

/// 空闲会话条目。
struct IdleSession {
    /// 会话
    session: Box<dyn SqlSession>,
    /// 归还时刻（粗时钟毫秒；见 [`coarse_now_ms`]）
    since_ms: u64,
    /// 创建时刻（粗时钟毫秒；用于最长寿命判定）
    created_ms: u64,
}

/// 一笔借出记录（泄漏检测：超过 `leak_threshold` 未归还会告警一次）。
struct Lease {
    /// 借出序号（日志里定位是哪一笔）
    id: u64,
    /// 借出时刻（粗时钟毫秒）
    since_ms: u64,
    /// 是否已告警（同一笔借出只警告一次，避免刷屏）
    reported: bool,
}

/// 系统粗时钟（毫秒）。
///
/// 为什么不用 `Instant::now()`：Windows 上它是 `QueryPerformanceCounter`，实测≈60 ns；
/// 而一次会话借还总共才 150 ns —— 两次取时间就占了 **78%**（实测 118.4 ns）。
/// 空闲超时是秒级判定，1 ms 精度完全够用：
/// - Windows：`GetTickCount64`（系统启动毫秒数，~3 ns，直接链接 kernel32，无需额外依赖）
/// - Unix：进程内固定 epoch 的 `Instant::elapsed()`（vDSO，~20 ns）
#[inline]
fn coarse_now_ms() -> u64 {
    #[cfg(windows)]
    {
        unsafe extern "system" {
            safe fn GetTickCount64() -> u64;
        }
        GetTickCount64()
    }
    #[cfg(unix)]
    {
        use std::sync::OnceLock;
        static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
        EPOCH
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis() as u64
    }
    #[cfg(not(any(windows, unix)))]
    {
        use std::sync::OnceLock;
        static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
        EPOCH
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis() as u64
    }
}

/// 空闲队列分片数：按 CPU 核数（2–16）。
///
/// 高并发下单一 `Mutex<VecDeque>` 会让所有线程串行（实测 8 线程比单线程慢 4.4 倍）；
/// 按线程分片后，各线程只抢自己的分片，锁争用基本消失。
fn shard_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, 16)
}

thread_local! {
    /// 本线程偏好的分片（首次借出时分配，之后固定 → 归还进同一分片，命中率最高）
    static LOCAL_SHARD: Cell<usize> = const { Cell::new(usize::MAX) };
}

/// 会话连接池。
pub struct SessionPool {
    /// 配置
    options: PoolOptions,
    /// 会话工厂
    factory: SessionFactory,
    /// 空闲会话分片队列（FIFO：队首最旧）
    shards: Box<[Mutex<VecDeque<IdleSession>>]>,
    /// 每分片空闲上限（总量≈`options.max`）
    per_shard_cap: usize,
    /// 空闲超时（毫秒，避免每次比较重新转换）
    idle_time_ms: u64,
    /// 分片分配计数器
    next_shard: AtomicUsize,
    /// 累计创建（每分片独立计数：高并发下各线程只写自己的 cacheline，避免伪共享）
    created: Box<[AtomicU64]>,
    /// 累计复用（分片独立）
    reused: Box<[AtomicU64]>,
    /// 累计丢弃（分片独立）
    discarded: Box<[AtomicU64]>,
    /// 活连接数（借出中 + 空闲）；总数受 [`PoolOptions::max`] 限制（`0` = 不限）。
    live: Mutex<usize>,
    /// 有连接归还/关闭/丢弃时唤醒等待空位的线程。
    wait: Condvar,
    /// 最长寿命（毫秒；`0` = 不限）
    max_lifetime_ms: u64,
    /// 空闲超过该毫秒数则借出前 ping（`0` = 不校验）
    validate_after_idle_ms: u64,
    /// 泄漏阈值（毫秒；`0` = 关闭泄漏检测）
    leak_ms: u64,
    /// 当前借出中的会话记录（泄漏检测用；正常借出归还后移除）
    leases: Mutex<Vec<Lease>>,
    /// 借出序号生成器
    next_lease: AtomicU64,
    /// 累计检测到的疑似泄漏次数
    leaks: AtomicU64,
}

impl SessionPool {
    /// 创建池。
    /// <param name="options">池配置</param>
    /// <param name="factory">会话工厂</param>
    /// <returns>会话池</returns>
    pub fn new(options: PoolOptions, factory: SessionFactory) -> Self {
        let shards = shard_count();
        let per_shard_cap = if options.max == 0 {
            0
        } else {
            options.max.div_ceil(shards)
        };
        Self {
            options,
            factory,
            shards: (0..shards)
                .map(|_| Mutex::new(VecDeque::new()))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            per_shard_cap,
            idle_time_ms: options.idle_time.as_millis() as u64,
            next_shard: AtomicUsize::new(0),
            created: (0..shards).map(|_| AtomicU64::new(0)).collect(),
            reused: (0..shards).map(|_| AtomicU64::new(0)).collect(),
            discarded: (0..shards).map(|_| AtomicU64::new(0)).collect(),
            live: Mutex::new(0),
            wait: Condvar::new(),
            max_lifetime_ms: options.max_lifetime.as_millis() as u64,
            validate_after_idle_ms: options.validate_after_idle.as_millis() as u64,
            leak_ms: options.leak_threshold.as_millis() as u64,
            leases: Mutex::new(Vec::new()),
            next_lease: AtomicU64::new(1),
            leaks: AtomicU64::new(0),
        }
    }

    /// 登记一笔借出（泄漏检测；`leak_threshold = 0` 时只发号不记账）。
    fn register_lease(&self, since_ms: u64) -> u64 {
        let id = self.next_lease.fetch_add(1, Ordering::Relaxed);
        if self.leak_ms > 0 {
            lock(&self.leases).push(Lease {
                id,
                since_ms,
                reported: false,
            });
        }
        id
    }

    /// 注销一笔借出（会话归还/丢弃时调用）。
    fn release_lease(&self, id: u64) {
        if self.leak_ms == 0 {
            return;
        }
        let mut leases = lock(&self.leases);
        if let Some(pos) = leases.iter().position(|l| l.id == id) {
            leases.swap_remove(pos);
        }
    }

    /// 扫描长借出：超过阈值的告警一次（`dhrust::logs::warn!`）并累计 `leaks`。
    ///
    /// 只在 `checkout` 时顺便扫描（`O(在借会话数)`，默认上限 64，开销可忽略），
    /// 不引入后台线程、不新增定时器。
    fn scan_leaks(&self) {
        if self.leak_ms == 0 {
            return;
        }
        let now_ms = coarse_now_ms();
        let mut newly: Vec<(u64, u64)> = Vec::new();
        {
            let mut leases = lock(&self.leases);
            for lease in leases.iter_mut() {
                if lease.reported {
                    continue;
                }
                let held_ms = now_ms.saturating_sub(lease.since_ms);
                if held_ms >= self.leak_ms {
                    lease.reported = true;
                    newly.push((lease.id, held_ms));
                }
            }
        }
        for (id, held_ms) in newly {
            self.leaks.fetch_add(1, Ordering::Relaxed);
            dhrust::logs::warn!(
                "连接池疑似泄漏：借出会话 #{id} 已持有 {:.1} 秒未归还（阈值 {} 秒）——检查是否长事务/在锁内做 IO/忘了释放；当前活连接 {}/{}，空闲 {}",
                held_ms as f64 / 1000.0,
                self.leak_ms as f64 / 1000.0,
                self.live_count(),
                self.options.max,
                self.idle_count()
            );
        }
    }

    /// 当前活连接数（借出中 + 空闲中）。
    pub fn live_count(&self) -> usize {
        *lock(&self.live)
    }

    /// 尝试占用一个连接名额：成功即 `live += 1` 并返回 `true`；已满返回 `false`。
    ///
    /// `options.max == 0` 视为不限（仍然计数，便于诊断）。
    fn try_reserve_slot(&self) -> bool {
        let mut live = lock(&self.live);
        if self.options.max == 0 || *live < self.options.max {
            *live += 1;
            true
        } else {
            false
        }
    }

    /// 释放 `n` 个连接名额并唤醒等待者。
    fn release_slots(&self, n: usize) {
        if n == 0 {
            return;
        }
        let mut live = lock(&self.live);
        *live = live.saturating_sub(n);
        drop(live);
        self.wait.notify_all();
    }

    /// 释放 1 个连接名额并唤醒一个等待者。
    fn release_slot(&self) {
        let mut live = lock(&self.live);
        *live = live.saturating_sub(1);
        drop(live);
        self.wait.notify_one();
    }

    /// 池满时等待状态变化（归还/丢弃/关闭），到 [`deadline`] 仍无空位则报错。
    fn wait_slot(&self, deadline: Instant) -> Result<()> {
        let live = lock(&self.live);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(self.pool_busy_error(*live));
        }
        let (guard, timeout) = self
            .wait
            .wait_timeout(live, remaining)
            .unwrap_or_else(|e| e.into_inner());
        let live = *guard;
        if timeout.timed_out() && live >= self.options.max && self.options.max > 0 {
            return Err(self.pool_busy_error(live));
        }
        Ok(())
    }

    /// 池满错误文案（带现场可定位的关键上下文）。
    fn pool_busy_error(&self, live: usize) -> crate::error::Error {
        crate::error::Error::Db(format!(
            "连接池已满：活连接 {live}/{}，等待 {} 秒仍无空位（拒绝新建连接；检查是否慢查询/长事务占着会话，或在连接串调大 PoolMaxSize）",
            self.options.max,
            POOL_WAIT_TIMEOUT.as_secs()
        ))
    }

    /// 池配置。
    pub fn options(&self) -> PoolOptions {
        self.options
    }

    /// 统计快照。
    pub fn stats(&self) -> PoolStats {
        PoolStats {
            created: self.created.iter().map(|c| c.load(Ordering::Relaxed)).sum(),
            reused: self.reused.iter().map(|c| c.load(Ordering::Relaxed)).sum(),
            discarded: self
                .discarded
                .iter()
                .map(|c| c.load(Ordering::Relaxed))
                .sum(),
            live: self.live_count(),
            idle: self.idle_count(),
            max: self.options.max,
            leaked: self.leaks.load(Ordering::Relaxed),
        }
    }

    /// 当前空闲会话数。
    pub fn idle_count(&self) -> usize {
        self.shards.iter().map(|shard| lock(shard).len()).sum()
    }

    /// 清空空闲会话（全部关闭；池仍可继续使用）。
    pub fn clear(&self) {
        let mut removed = 0usize;
        for shard in self.shards.iter() {
            let mut idle = lock(shard);
            removed += idle.len();
            idle.clear();
        }
        self.release_slots(removed);
    }

    /// 预热：预建 `count` 个会话放入空闲分片（失败即停止，返回成功数）。
    ///
    /// **为什么值得预热**：建连不是免费的——MySQL 一次建连要「TCP 连接 + 认证握手 +
    /// 会话初始化（`SET NAMES`）」，约 **3~4 次往返**（本地回环 ≈ 300~400 µs，远程按 RTT 放大）。
    /// 冷启动时首批并发请求会各自承担这笔开销，预热把这笔成本前置到启动阶段。
    ///
    /// 一般经 [`crate::dal::Dal::warmup_pool`] 调用（连接串 `PoolMinSize=n` 也可自动预热）。
    pub fn prewarm(&self, count: usize) -> usize {
        if self.per_shard_cap == 0 || self.idle_time_ms == 0 {
            return 0;
        }
        let mut created = 0usize;
        for offset in 0..count {
            if !self.try_reserve_slot() {
                break;
            }
            let Ok(session) = (self.factory)() else {
                self.release_slot();
                break;
            };
            let index = offset % self.shards.len();
            let now_ms = coarse_now_ms();
            let full = {
                let mut idle = lock(&self.shards[index]);
                if idle.len() >= self.per_shard_cap {
                    true
                } else {
                    idle.push_back(IdleSession {
                        session,
                        since_ms: now_ms,
                        created_ms: now_ms,
                    });
                    false
                }
            };
            if full {
                self.release_slot();
                break;
            }
            self.note_create(index);
            created += 1;
        }
        created
    }

    /// 记一次丢弃（写入本线程分片的计数）。
    fn note_discard(&self, index: usize) {
        self.discarded[index % self.discarded.len()].fetch_add(1, Ordering::Relaxed);
    }

    /// 记一次新建（写入本线程分片的计数）。
    fn note_create(&self, index: usize) {
        self.created[index % self.created.len()].fetch_add(1, Ordering::Relaxed);
    }

    /// 记一次复用（写入本线程分片的计数）。
    fn note_reuse(&self, index: usize) {
        self.reused[index % self.reused.len()].fetch_add(1, Ordering::Relaxed);
    }

    /// 偏好的分片（首次借出时分配并缓存到线程本地）。
    fn shard_index(&self) -> usize {
        let n = self.shards.len();
        if n == 1 {
            return 0;
        }
        let cached = LOCAL_SHARD.with(|cell| cell.get());
        if cached != usize::MAX {
            return cached % n;
        }
        let index = self.next_shard.fetch_add(1, Ordering::Relaxed) % n;
        LOCAL_SHARD.with(|cell| cell.set(index));
        index
    }

    /// 把就绪的会话包装成池化会话（登记借出、记一次新建/复用计数）。
    fn lease(
        self: &Arc<Self>,
        session: Box<dyn SqlSession>,
        created_ms: u64,
        index: usize,
        fresh: bool,
    ) -> Box<dyn SqlSession> {
        let leased_ms = coarse_now_ms();
        let lease_id = self.register_lease(leased_ms);
        if fresh {
            self.note_create(index);
        } else {
            self.note_reuse(index);
        }
        Box::new(PooledSession::new(
            session,
            self.clone(),
            created_ms,
            lease_id,
        ))
    }

    /// 借出一个会话：优先复用空闲会话；无空闲时占用名额新建（**连接总数受 `options.max` 限制**）。
    ///
    /// 池满时等待别的线程归还/丢弃连接（最多 [`POOL_WAIT_TIMEOUT`]），超时返回明确错误；
    /// 等待期间若有人归还，会重新尝试复用空闲（不再新建）。
    ///
    /// 复用前两道关：① 超过 `max_lifetime` 的丢弃重建；② 空闲超过 `validate_after_idle`
    /// 的先 `ping` 一次，失败就丢弃重建（不把错误抛给调用方）。
    /// <returns>池化会话（归还由 `Drop` 自动完成）</returns>
    pub(crate) fn checkout(self: &Arc<Self>) -> Result<Box<dyn SqlSession>> {
        let start = self.shard_index();
        let deadline = Instant::now() + POOL_WAIT_TIMEOUT;
        loop {
            // 0) 顺手扫一遍长借出（泄漏告警；O(在借会话数)，默认上限很小）
            self.scan_leaks();
            // 1) 优先复用空闲（本线程分片优先，其次其它分片）
            if let Some((index, mut session, created_ms, idle_ms)) = self.take_any_idle(start) {
                if self.validate_after_idle_ms > 0 && idle_ms >= self.validate_after_idle_ms {
                    if let Err(e) = session.ping() {
                        self.note_discard(index);
                        drop(session);
                        self.release_slot();
                        dhrust::logs::warn!(
                            "连接池：空闲 {:.1} 秒的会话存活校验失败，已丢弃并重建（{e}）",
                            idle_ms as f64 / 1000.0
                        );
                        continue;
                    }
                }
                return Ok(self.lease(session, created_ms, index, false));
            }
            // 2) 有空名额 → 新建（总数受 options.max 限制；max=0 = 不限）
            if self.try_reserve_slot() {
                let created_ms = coarse_now_ms();
                match (self.factory)() {
                    Ok(session) => return Ok(self.lease(session, created_ms, start, true)),
                    Err(e) => {
                        self.release_slot();
                        return Err(e);
                    }
                }
            }
            // 3) 池满 → 等归还/丢弃，再回到 1) 重试
            self.wait_slot(deadline)?;
        }
    }

    /// 归还会话（仅供 `PooledSession` 调用）。
    fn checkin(&self, session: Box<dyn SqlSession>, created_ms: u64) {
        let index = self.shard_index();
        let now_ms = coarse_now_ms();
        // 寿命到期的不再回池（下次重建）
        let too_old = self.max_lifetime_ms > 0
            && now_ms.saturating_sub(created_ms) > self.max_lifetime_ms;
        // `max=0` 或 `idle_time=0` 都表示「不缓存空闲会话」（后者对齐原有语义）
        if self.per_shard_cap == 0 || self.idle_time_ms == 0 || too_old {
            self.note_discard(index);
            drop(session);
            self.release_slot();
            return;
        }
        let (expired, rejected) = {
            let mut idle = lock(&self.shards[index]);
            let expired = self.sweep_expired(&mut idle, index, now_ms);
            if idle.len() >= self.per_shard_cap {
                (expired, true)
            } else {
                idle.push_back(IdleSession {
                    session,
                    since_ms: now_ms,
                    created_ms,
                });
                (expired, false)
            }
        };
        if expired > 0 {
            self.release_slots(expired);
        }
        if rejected {
            self.release_slot();
        } else {
            // 新归还的空闲会话可能正被池满挡住的线程复用 → 唤醒一个
            self.wait.notify_one();
        }
    }

    /// 按「本线程分片 → 其它分片」顺序取一个空闲会话（带创建时刻与空闲时长）。
    fn take_any_idle(&self, start: usize) -> Option<(usize, Box<dyn SqlSession>, u64, u64)> {
        let n = self.shards.len();
        if let Some((session, created_ms, idle_ms)) = self.take_idle(start) {
            return Some((start, session, created_ms, idle_ms));
        }
        for offset in 1..n {
            let index = (start + offset) % n;
            if let Some((session, created_ms, idle_ms)) = self.take_idle(index) {
                return Some((index, session, created_ms, idle_ms));
            }
        }
        None
    }

    /// 从指定分片取出一个「未过期且未超寿命」的空闲会话（顺带清理其它项）。
    fn take_idle(&self, index: usize) -> Option<(Box<dyn SqlSession>, u64, u64)> {
        let now_ms = coarse_now_ms();
        let mut dropped = 0usize;
        let mut found = None;
        {
            let mut idle = lock(&self.shards[index]);
            while let Some(entry) = idle.pop_front() {
                let idle_ms = now_ms.saturating_sub(entry.since_ms);
                let expired = idle_ms > self.idle_time_ms;
                let aged = self.max_lifetime_ms > 0
                    && now_ms.saturating_sub(entry.created_ms) > self.max_lifetime_ms;
                if !expired && !aged {
                    found = Some((entry.session, entry.created_ms, idle_ms));
                    break;
                }
                dropped += 1;
                self.note_discard(index);
            }
        }
        if dropped > 0 {
            self.release_slots(dropped);
        }
        found
    }

    /// 清理队首的过期会话（FIFO 队列，过期者必在队首连续分布），返回清理条数。
    fn sweep_expired(&self, idle: &mut VecDeque<IdleSession>, index: usize, now_ms: u64) -> usize {
        let mut count = 0usize;
        while let Some(entry) = idle.front() {
            if now_ms.saturating_sub(entry.since_ms) > self.idle_time_ms {
                idle.pop_front();
                self.note_discard(index);
                count += 1;
            } else {
                break;
            }
        }
        count
    }
}

/// 池化会话：代理底层会话，`Drop` 时自动归还。
struct PooledSession {
    /// 底层会话（`Drop` 时取出）
    inner: Option<Box<dyn SqlSession>>,
    /// 所属池
    pool: Arc<SessionPool>,
    /// 创建时刻（粗时钟毫秒；归还时用于最长寿命判定）
    created_ms: u64,
    /// 借出序号（泄漏检测记录）
    lease_id: u64,
    /// 是否处于事务中
    in_tx: bool,
    /// 是否已损坏（连接级错误 → 归还时关闭）
    broken: bool,
}

impl PooledSession {
    /// 包装底层会话。
    fn new(
        inner: Box<dyn SqlSession>,
        pool: Arc<SessionPool>,
        created_ms: u64,
        lease_id: u64,
    ) -> Self {
        Self {
            inner: Some(inner),
            pool,
            created_ms,
            lease_id,
            in_tx: false,
            broken: false,
        }
    }

    /// 底层会话引用。
    fn inner_mut(&mut self) -> &mut dyn SqlSession {
        self.inner.as_mut().expect("池化会话不可用").as_mut()
    }

    /// 记录调用结果：**连接级**错误才标记损坏（归还时关闭，避免坏连接污染池）。
    ///
    /// 2026-12-24：不再对所有错误一刀切丢弃。现场 MySQL 报
    /// `ERROR 1461 Can't create more than max_prepared_stmt_count` 时，服务端只是拒绝
    /// 本次 prepare（错误包已完整读完，连接状态健康）；旧行为把它判坏 → 丢弃连接 →
    /// 下次重开新连接重新 prepare → 继续撞 1461，变成自激的连接风暴。
    fn note<T>(&mut self, result: &Result<T>) {
        if let Err(e) = result
            && is_connection_level_error(e)
        {
            self.broken = true;
        }
    }
}

impl SqlSession for PooledSession {
    fn kind(&self) -> DatabaseKind {
        self.inner.as_ref().expect("池化会话不可用").kind()
    }

    /// 存活校验透传：连接级错误会标记损坏（归还时关闭）。
    fn ping(&mut self) -> Result<()> {
        let result = self.inner_mut().ping();
        self.note(&result);
        result
    }

    fn execute(&mut self, sql: &str, params: &[DbValue]) -> Result<u64> {
        let result = self.inner_mut().execute(sql, params);
        self.note(&result);
        result
    }

    fn query(&mut self, sql: &str, params: &[DbValue]) -> Result<RowSet> {
        let result = self.inner_mut().query(sql, params);
        self.note(&result);
        result
    }

    fn begin(&mut self) -> Result<()> {
        let result = self.inner_mut().begin();
        if result.is_ok() {
            self.in_tx = true;
        }
        self.note(&result);
        result
    }

    fn commit(&mut self) -> Result<()> {
        let result = self.inner_mut().commit();
        if result.is_ok() {
            self.in_tx = false;
        }
        self.note(&result);
        result
    }

    fn rollback(&mut self) -> Result<()> {
        let result = self.inner_mut().rollback();
        if result.is_ok() {
            self.in_tx = false;
        }
        self.note(&result);
        result
    }

    fn last_identity(&mut self) -> Result<i64> {
        let result = self.inner_mut().last_identity();
        self.note(&result);
        result
    }

    fn last_identity_of(&mut self, table: &str) -> Result<i64> {
        let result = self.inner_mut().last_identity_of(table);
        self.note(&result);
        result
    }

    /// 当前是否在显式事务中（由 `begin`/`commit`/`rollback` 维护）——并行批量写靠它判定能不能额外借连接。
    fn in_transaction(&self) -> bool {
        self.in_tx
    }

    /// 原生批量插入能力判定透传（池化包装不能把它吞成默认 `false`，否则快路永远不生效）。
    fn can_insert_rows_native(&self, columns: &[&str], rows: &[Vec<DbValue>]) -> bool {
        self.inner
            .as_ref()
            .expect("池化会话不可用")
            .can_insert_rows_native(columns, rows)
    }

    /// 原生批量插入透传（失败按连接/业务错误分类，交给 `note` 决定是否归还）。
    fn insert_rows_native(
        &mut self,
        table: &str,
        columns: &[&str],
        rows: &[Vec<DbValue>],
    ) -> Result<u64> {
        let result = self.inner_mut().insert_rows_native(table, columns, rows);
        self.note(&result);
        result
    }

    fn insert_and_get_identity(
        &mut self,
        sql: &str,
        params: &[DbValue],
        table: Option<&str>,
    ) -> Result<i64> {
        let result = self.inner_mut().insert_and_get_identity(sql, params, table);
        self.note(&result);
        result
    }

    fn table_exists(&mut self, table: &str) -> Result<bool> {
        let result = self.inner_mut().table_exists(table);
        self.note(&result);
        result
    }

    fn table_columns(&mut self, table: &str) -> Result<Vec<String>> {
        let result = self.inner_mut().table_columns(table);
        self.note(&result);
        result
    }
}

impl Drop for PooledSession {
    fn drop(&mut self) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        self.pool.release_lease(self.lease_id);
        if self.broken || self.in_tx {
            let index = self.pool.shard_index();
            self.pool.note_discard(index);
            drop(inner);
            self.pool.release_slot();
        } else {
            self.pool.checkin(inner, self.created_ms);
        }
    }
}

/// 是否「连接级」错误（断连 / IO / 超时；连接可能不干净，归还时必须关闭）。
///
/// 判定口径：`Error::Io`，或数据库错误文本带连接异常标记 —— `mysql.rs::map_err` 对
/// 非 `MySqlError` 的驱动/IO 错误加 `MySQL 连接异常：` 前缀；其它驱动按常见断连文案兜底。
/// 业务 / 语句级错误（重复键、语法、MySQL 1461 等）**不**判坏连接（连接状态仍健康）。
fn is_connection_level_error(e: &crate::error::Error) -> bool {
    match e {
        crate::error::Error::Io(_) => true,
        crate::error::Error::Db(msg) => {
            const MARKERS: [&str; 8] = [
                "连接异常",
                "连接已断开",
                "连接关闭",
                "Lost connection",
                "broken pipe",
                "Broken pipe",
                "server has gone away",
                "timed out",
            ];
            MARKERS.iter().any(|m| msg.contains(m))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// 测试用会话：不访问任何真实数据库。
    struct MockSession {
        /// 执行失败时返回的错误文案（`None` = 正常）。
        fail: Option<&'static str>,
        /// `ping` 是否失败（模拟池里攥着一条已被中间设备掐断的会话）。
        ping_fail: bool,
        /// `ping` 调用次数。
        pings: Arc<AtomicUsize>,
    }

    impl SqlSession for MockSession {
        fn kind(&self) -> DatabaseKind {
            DatabaseKind::Sqlite
        }

        fn ping(&mut self) -> Result<()> {
            self.pings.fetch_add(1, Ordering::Relaxed);
            if self.ping_fail {
                Err(crate::error::Error::Db(
                    "MySQL 连接异常：模拟 ping 失败".into(),
                ))
            } else {
                Ok(())
            }
        }

        fn execute(&mut self, _sql: &str, _params: &[DbValue]) -> Result<u64> {
            match self.fail {
                Some(msg) => Err(crate::error::Error::Db(msg.to_string())),
                None => Ok(1),
            }
        }

        fn query(&mut self, _sql: &str, _params: &[DbValue]) -> Result<RowSet> {
            Ok(RowSet::default())
        }

        fn begin(&mut self) -> Result<()> {
            Ok(())
        }

        fn commit(&mut self) -> Result<()> {
            Ok(())
        }

        fn rollback(&mut self) -> Result<()> {
            Ok(())
        }

        fn last_identity(&mut self) -> Result<i64> {
            Ok(0)
        }

        fn table_exists(&mut self, _table: &str) -> Result<bool> {
            Ok(true)
        }

        fn table_columns(&mut self, _table: &str) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// 构建测试池：返回（池，创建计数，ping 计数）。
    fn mock_pool_with(
        options: PoolOptions,
        fail: Option<&'static str>,
        ping_fail: bool,
    ) -> (Arc<SessionPool>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let created = Arc::new(AtomicUsize::new(0));
        let pings = Arc::new(AtomicUsize::new(0));
        let counter = created.clone();
        let ping_counter = pings.clone();
        let factory: SessionFactory = Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(MockSession {
                fail,
                ping_fail,
                pings: ping_counter.clone(),
            }))
        });
        (
            Arc::new(SessionPool::new(options, factory)),
            created,
            pings,
        )
    }

    /// 构建测试池：返回（池，创建计数）。
    fn mock_pool(options: PoolOptions, fail: Option<&'static str>) -> (Arc<SessionPool>, Arc<AtomicUsize>) {
        let (pool, created, _) = mock_pool_with(options, fail, false);
        (pool, created)
    }

    #[test]
    fn checkout_reuses_returned_session() {
        let (pool, created) = mock_pool(PoolOptions::default(), None);

        let session = pool.checkout().unwrap();
        drop(session);
        let session = pool.checkout().unwrap();
        drop(session);

        assert_eq!(created.load(Ordering::Relaxed), 1, "归还后应复用同一会话");
        let stats = pool.stats();
        assert_eq!(stats.created, 1);
        assert_eq!(stats.reused, 1);
        assert_eq!(pool.idle_count(), 1);
    }

    #[test]
    fn expired_idle_session_is_recreated() {
        let options = PoolOptions {
            idle_time: Duration::ZERO,
            ..PoolOptions::default()
        };
        let (pool, created) = mock_pool(options, None);

        drop(pool.checkout().unwrap());
        let _session = pool.checkout().unwrap();

        assert_eq!(created.load(Ordering::Relaxed), 2, "过期会话应重新创建");
        assert_eq!(pool.stats().discarded, 1);
    }

    #[test]
    fn max_zero_closes_returned_sessions() {
        let options = PoolOptions {
            max: 0,
            ..PoolOptions::default()
        };
        let (pool, created) = mock_pool(options, None);

        drop(pool.checkout().unwrap());
        let _session = pool.checkout().unwrap();

        assert_eq!(created.load(Ordering::Relaxed), 2);
        assert_eq!(pool.idle_count(), 0);
    }

    #[test]
    fn transactional_session_is_not_reused() {
        let (pool, created) = mock_pool(PoolOptions::default(), None);

        let mut session = pool.checkout().unwrap();
        session.begin().unwrap();
        drop(session); // 未提交/回滚 → 直接关闭

        let _session = pool.checkout().unwrap();
        assert_eq!(created.load(Ordering::Relaxed), 2);
        assert_eq!(pool.stats().discarded, 1);
    }

    #[test]
    fn failed_session_is_not_reused() {
        // 连接级错误（断连/IO）：会话可能已不干净 → 归还时关闭
        let (pool, created) = mock_pool(PoolOptions::default(), Some("MySQL 连接异常：模拟故障"));

        let mut session = pool.checkout().unwrap();
        assert!(session.execute("boom", &[]).is_err());
        drop(session);

        let _session = pool.checkout().unwrap();
        assert_eq!(created.load(Ordering::Relaxed), 2, "连接级出错的会话不应回池");
        assert_eq!(pool.stats().discarded, 1);
    }

    /// **业务/语句级错误不丢连接**（2026-12-24）：现场 MySQL 1461（预处理语句满）只是本次
    /// prepare 被拒，连接协议状态仍健康；旧实现把所有 Err 判坏 → 每条报错丢弃并重连 → 风暴。
    #[test]
    fn business_error_session_is_reused() {
        let (pool, created) = mock_pool(
            PoolOptions::default(),
            Some("MySQL 错误：MySqlError { ERROR 1461 (42000): Can't create more than max_prepared_stmt_count }"),
        );

        let mut session = pool.checkout().unwrap();
        assert!(session.execute("boom", &[]).is_err());
        drop(session);

        let _session = pool.checkout().unwrap();
        assert_eq!(created.load(Ordering::Relaxed), 1, "语句级错误后连接应回池复用");
        assert_eq!(pool.stats().discarded, 0);
    }

    /// **连接总数封顶**：`max` 是活连接上限（借出 + 空闲），满了等待空位、不新建。
    #[test]
    fn pool_caps_total_live_connections_and_waits() {
        let options = PoolOptions {
            max: 2,
            ..PoolOptions::default()
        };
        let (pool, created) = mock_pool(options, None);

        let s1 = pool.checkout().unwrap();
        let s2 = pool.checkout().unwrap();
        assert_eq!(pool.live_count(), 2, "借出 2 条应占满名额");

        let waiter_pool = pool.clone();
        let waiter = std::thread::spawn(move || {
            let s = waiter_pool.checkout().unwrap();
            drop(s);
        });
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(created.load(Ordering::Relaxed), 2, "池满时不得继续新建连接");
        assert_eq!(pool.live_count(), 2);

        drop(s1); // 归还 1 条 → 唤醒等待者复用空闲
        waiter.join().unwrap();
        assert_eq!(created.load(Ordering::Relaxed), 2, "空位释放后应复用空闲会话而非新建");
        assert_eq!(pool.live_count(), 2);
        drop(s2);
        assert_eq!(pool.idle_count(), 2);
    }

    /// **最长寿命**：借出+空闲合计超过 `max_lifetime` 的会话不再复用（丢弃重建）。
    #[test]
    fn lifetime_expired_session_is_recreated() {
        let options = PoolOptions {
            max_lifetime: Duration::from_millis(10),
            ..PoolOptions::default()
        };
        let (pool, created) = mock_pool(options, None);

        drop(pool.checkout().unwrap());
        std::thread::sleep(Duration::from_millis(30));
        let _session = pool.checkout().unwrap();

        assert_eq!(created.load(Ordering::Relaxed), 2, "寿命到期应丢弃重建");
        assert_eq!(pool.stats().discarded, 1);
    }

    /// **借出前存活校验**：空闲超过阈值的会话先 `ping`；ping 失败则丢弃重建、不报错给调用方。
    #[test]
    fn idle_session_is_pinged_and_dead_one_replaced() {
        let options = PoolOptions {
            validate_after_idle: Duration::from_millis(5),
            ..PoolOptions::default()
        };

        // 活着：ping 一次后复用
        let (pool, created, pings) = mock_pool_with(options, None, false);
        drop(pool.checkout().unwrap());
        std::thread::sleep(Duration::from_millis(20));
        drop(pool.checkout().unwrap());
        assert_eq!(created.load(Ordering::Relaxed), 1, "存活校验通过应复用");
        assert_eq!(pings.load(Ordering::Relaxed), 1, "空闲超阈值借出前应 ping 一次");

        // 已断：ping 失败 → 丢弃重建
        let (pool, created, _) = mock_pool_with(options, None, true);
        drop(pool.checkout().unwrap());
        std::thread::sleep(Duration::from_millis(20));
        let _session = pool.checkout().unwrap();
        assert_eq!(created.load(Ordering::Relaxed), 2, "ping 失败的会话应丢弃重建");
        assert_eq!(pool.stats().discarded, 1);
    }

    /// **泄漏检测**：借出超过阈值未归还计入 `leaked`，同一笔借出只报一次。
    #[test]
    fn leaked_lease_is_reported_once() {
        let options = PoolOptions {
            leak_threshold: Duration::from_millis(10),
            ..PoolOptions::default()
        };
        let (pool, _created) = mock_pool(options, None);

        let held = pool.checkout().unwrap();
        std::thread::sleep(Duration::from_millis(25));
        drop(pool.checkout().unwrap()); // 任意一次借出都会触发扫描
        assert_eq!(pool.stats().leaked, 1, "超过阈值未归还应计入泄漏");
        drop(pool.checkout().unwrap());
        assert_eq!(pool.stats().leaked, 1, "同一笔借出只告警一次");
        drop(held);
        assert_eq!(pool.stats().live, 2, "归还后仍活着（空闲）2 条");
        assert_eq!(pool.stats().idle, 2);
        assert_eq!(pool.stats().max, DEFAULT_MAX_CONNECTIONS);
    }

    #[test]
    fn committed_transaction_session_is_reused() {
        let (pool, created) = mock_pool(PoolOptions::default(), None);

        let mut session = pool.checkout().unwrap();
        session.begin().unwrap();
        session.commit().unwrap();
        drop(session);

        let _session = pool.checkout().unwrap();
        assert_eq!(created.load(Ordering::Relaxed), 1, "已提交事务的会话可复用");
    }

    #[test]
    fn clear_pool_closes_idle_sessions() {
        let (pool, created) = mock_pool(PoolOptions::default(), None);

        drop(pool.checkout().unwrap());
        assert_eq!(pool.idle_count(), 1);
        pool.clear();
        assert_eq!(pool.idle_count(), 0);

        let _session = pool.checkout().unwrap();
        assert_eq!(created.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn dal_pool_reuses_sqlite_session_and_can_be_disabled() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rcode-pool-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("pool.db");
        let conn = format!("Data Source={};Provider=SQLite", db.display());

        let model = crate::model::EntityModel::parse(
            r#"<EntityModel><Tables><Table Name="Item" TableName="DH_Item"><Columns>
            <Column Name="Id" DataType="Int32" Identity="True" PrimaryKey="True" />
            <Column Name="Code" DataType="String" Length="50" />
            </Columns></Table></Tables></EntityModel>"#,
        )
        .unwrap();
        let dal = crate::dal::Dal::open_with_model(&conn, model).unwrap();
        dal.sync_schema().unwrap();
        let table = dal.table("Item").unwrap();

        {
            let mut session = dal.open_session().unwrap();
            table
                .insert(session.as_mut(), &[("Code", "A1".into())])
                .unwrap();
        } // 归还到池

        // sync_schema 已建立并归还过一路连接：全程只应存在一个连接，后续均为复用
        let stats = dal.pool_stats();
        assert_eq!(stats.created, 1, "全程只应建立一个连接");

        let reused_before = stats.reused;
        {
            let mut session = dal.open_session().unwrap();
            let count = table.count(session.as_mut(), None).unwrap();
            assert_eq!(count, 1);
        }
        assert_eq!(
            dal.pool_stats().reused,
            reused_before + 1,
            "后续会话应复用池内连接"
        );

        // Pooling=false：不再复用（统计保持缺省）
        let conn2 = format!("Data Source={};Provider=SQLite;Pooling=false", db.display());
        let dal2 = crate::dal::Dal::open(&conn2).unwrap();
        assert!(!dal2.pooling_enabled());
        let s1 = dal2.open_session().unwrap();
        let s2 = dal2.open_session().unwrap();
        assert_eq!(dal2.pool_stats(), PoolStats::default());
        drop(s1);
        drop(s2);

        dal.clear_pool();
        drop(dal);
        drop(dal2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
