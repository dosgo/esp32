//! Web ↔ ADB 命令通道。
//!
//! Web 任务和 USB/ADB 任务跑在同一个 executor 里，通过队列 + 结果槽通信：
//!
//! ```text
//! 浏览器 POST /adb    ──► CMD_CH   ──► adb 会话任务 ──► 手机
//! 浏览器 GET  /result ◄── 结果槽  ◄── adb 会话任务 ◄── 手机
//! ```
//!
//! **为什么不做成「POST 里同步等结果」**：`web_task` 是单任务串行处理连接，
//! 一个 POST 卡 20 秒等 ADB，这期间浏览器发的 `/status` 轮询全部超时，
//! 页面显示「板子无响应」，后续命令也全部 `NetworkError`。
//! 所以改成异步：POST 只负责把命令塞进队列立即返回，前端再轮询 `/result`。

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use heapless::String;

/// 命令最大长度（一条 shell 命令足够）
pub const CMD_MAX: usize = 256;
/// 结果最大长度。`dumpsys` 之类输出可能很长，超出部分截断。
pub const RESULT_MAX: usize = 4096;

pub type Cmd = String<CMD_MAX>;
pub type Result = String<RESULT_MAX>;
/// 内部任务（热点监控）的结果类型，比 Web 结果槽小很多。
pub type InternalText = String<2048>;

/// 队列里的一条命令：id + 命令原文
pub struct Job {
    pub id: u32,
    pub cmd: Cmd,
    /// true = 板子内部任务（热点监控）提交的，结果走 `INTERNAL` 槽，
    /// 不占用 Web 的结果槽，避免和用户手动命令互相抢。
    pub internal: bool,
}

/// 待执行命令队列（深度 4）
pub static CMD_CH: Channel<CriticalSectionRawMutex, Job, 4> = Channel::new();

/// 命令 ID 计数器：每条命令提交时分配一个唯一 id，
/// 结果槽里带上这个 id，前端只认自己那条命令的 id。
///
/// **为什么不能只用 seq 比较大小**：seq 是「完成计数」，如果上一条结果
/// 因为某种原因没被取走（比如前端刷新、请求超时重试），它的 seq 可能
/// 已经比新命令的基线大了，前端就会把它当成自己的结果 —— 实测表现为
/// 「本次点击显示上次的结果」，整体错位一格。
/// 用唯一 id 精确匹配就没有这个问题。
pub static NEXT_ID: AtomicU32 = AtomicU32::new(1);

/// 板子内部任务的执行状态。
/// 用临界区保护的静态变量而不是 Mutex<async>，因为 Web 侧只是快速读写，
/// 不需要 await，用同步的 critical_section 更简单也不会卡 executor。
pub struct Slot {
    /// 0=空闲 1=执行中 2=有结果待取
    pub state: u8,
    /// 这条结果对应哪条命令（前端按它精确匹配）
    pub id: u32,
    pub text: Result,
}

static SLOT_LOCK: critical_section::Mutex<core::cell::RefCell<Slot>> =
    critical_section::Mutex::new(core::cell::RefCell::new(Slot {
        state: 0,
        id: 0,
        text: String::new(),
    }));

/// 内部任务（热点监控）专用结果槽，与上面的 Web 槽完全隔离。
/// 内部命令的输出通常很短，2048 字节足够。
pub struct InternalSlot {
    pub state: u8,
    pub id: u32,
    pub text: InternalText,
}

static INTERNAL_LOCK: critical_section::Mutex<core::cell::RefCell<InternalSlot>> =
    critical_section::Mutex::new(core::cell::RefCell::new(InternalSlot {
        state: 0,
        id: 0,
        text: String::new(),
    }));

/// 手机是否已就绪（认证通过且能执行命令）
pub static ADB_READY: AtomicBool = AtomicBool::new(false);
/// 累计执行成功的命令数
pub static CMD_COUNT: AtomicU32 = AtomicU32::new(0);
/// 最近一次错误（0=无，1=队列满，2=超时，3=USB 未就绪）
pub static LAST_ERROR: AtomicU32 = AtomicU32::new(0);

pub fn set_ready(v: bool) {
    ADB_READY.store(v, Ordering::Relaxed);
}

pub fn is_ready() -> bool {
    ADB_READY.load(Ordering::Relaxed)
}

/// Web 侧提交一条命令，返回分配的命令 id（0 表示队列满）。
pub fn submit(cmd: &str) -> u32 {
    submit_inner(cmd, false)
}

/// 板子内部任务提交命令（热点监控用）。结果写进 `INTERNAL` 槽，
/// Web 的 `/result` 永远取不到它，两边互不干扰。
///
/// **提交时就占住内部槽**：`publish` 靠「INTERNAL 槽里有没有这个 id」
/// 判断该写哪个槽，而 ADB 会话取到 job 之前有一个时间窗。若不提前占位，
/// 结果可能落进 Web 槽，导致前端错位一格。
pub fn submit_internal(cmd: &str) -> u32 {
    let id = submit_inner(cmd, true);
    if id != 0 {
        critical_section::with(|cs| {
            let mut s = INTERNAL_LOCK.borrow(cs).borrow_mut();
            s.id = id;
            s.state = 1;
            s.text.clear();
        });
    }
    id
}

fn submit_inner(cmd: &str, internal: bool) -> u32 {
    let mut s: Cmd = String::new();
    if s.push_str(cmd.trim()).is_err() {
        let cut = cmd.char_indices().take_while(|(i, _)| *i < CMD_MAX - 1).last();
        let end = cut.map(|(i, c)| i + c.len_utf8()).unwrap_or(0);
        s.clear();
        let _ = s.push_str(&cmd[..end]);
    }
    let id = NEXT_ID.fetch_add(1, Ordering::AcqRel);
    let job = Job {
        id,
        cmd: s,
        internal,
    };
    if CMD_CH.try_send(job).is_ok() {
        id
    } else {
        0
    }
}

/// ADB 侧：取一条待执行命令
pub async fn next_job() -> Job {
    CMD_CH.receive().await
}

/// ADB 侧：标记「开始执行」（并记下是哪条命令，便于前端看到进度）
pub fn mark_running(id: u32) {
    critical_section::with(|cs| {
        let mut s = SLOT_LOCK.borrow(cs).borrow_mut();
        s.state = 1;
        s.id = id;
        s.text.clear();
    });
}

/// ADB 侧：写入结果。内部命令进 `INTERNAL` 槽，Web 命令进正常槽。
pub fn publish(id: u32, text: &str) {
    // 先判断这条 id 是不是内部任务（内部任务发起时会把 id 写进 INTERNAL 槽）
    let to_internal = critical_section::with(|cs| {
        let s = INTERNAL_LOCK.borrow(cs).borrow();
        s.id == id && (s.state == 1 || s.state == 2)
    });
    if to_internal {
        critical_section::with(|cs| {
            let mut s = INTERNAL_LOCK.borrow(cs).borrow_mut();
            s.text.clear();
            let _ = s.text.push_str(text);
            s.state = 2;
        });
        return;
    }
    critical_section::with(|cs| {
        let mut s = SLOT_LOCK.borrow(cs).borrow_mut();
        s.id = id;
        s.text.clear();
        let _ = s.text.push_str(text);
        s.state = 2;
    });
}

/// ADB 侧：内部任务开始执行
pub fn mark_running_internal(id: u32) {
    critical_section::with(|cs| {
        let mut s = INTERNAL_LOCK.borrow(cs).borrow_mut();
        s.state = 1;
        s.id = id;
        s.text.clear();
    });
}

/// 内部任务：按 id 取结果，取走即清空。
pub fn take_internal(id: u32) -> Option<String<2048>> {
    critical_section::with(|cs| {
        let mut s = INTERNAL_LOCK.borrow(cs).borrow_mut();
        if s.state == 2 && s.id == id {
            let mut out: String<2048> = String::new();
            let _ = out.push_str(&s.text);
            s.text.clear();
            s.state = 0;
            s.id = 0;
            Some(out)
        } else {
            None
        }
    })
}

/// Web 侧：按命令 id 精确取结果，返回 (state, text)。
///
/// **只有 id 匹配时才读走并清空**。这样：
/// - 上一条命令遗留的结果不会被当成本条的输出（错位一格的根因）
/// - 多个请求并发轮询时不会互相抢走结果
pub fn take_result(id: u32) -> (u8, Result, u32) {
    critical_section::with(|cs| {
        let mut s = SLOT_LOCK.borrow(cs).borrow_mut();
        let state = s.state;
        let cur_id = s.id;
        let mut out: Result = String::new();
        if state == 2 && cur_id == id {
            let _ = out.push_str(&s.text);
            s.text.clear();
            s.state = 0;
            s.id = 0;
        } else if state == 2 && cur_id != id {
            // 槽里是别的命令的结果：不动它，让对应的请求来取
            return (2, out, cur_id);
        }
        (state, out, cur_id)
    })
}
