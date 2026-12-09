//! Web ↔ ADB 命令通道。
//!
//! Web 任务和 USB/ADB 任务跑在同一个 executor 里，通过两个 `Channel` 通信：
//!
//! ```text
//! 浏览器 POST /adb  ──► CMD_CH   ──► adb 会话任务 ──► 手机
//! 浏览器 GET /result ◄── RES_CH  ◄── adb 会话任务 ◄── 手机
//! ```
//!
//! adb 会话是**独占**的（一条 USB 连接只能有一个握手状态），所以命令必须
//! 串行化，用单生产者单消费者队列天然满足这个约束。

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

/// 待执行命令队列（深度 4，够用且省内存）
pub static CMD_CH: Channel<CriticalSectionRawMutex, Cmd, 4> = Channel::new();
/// 执行结果队列
pub static RES_CH: Channel<CriticalSectionRawMutex, Result, 4> = Channel::new();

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

/// Web 侧提交一条命令。队列满时返回 false，让 HTTP 直接回 503。
pub fn submit(cmd: &str) -> bool {
    let mut s: Cmd = String::new();
    if s.push_str(cmd.trim()).is_err() {
        // 超长命令截断到 CMD_MAX
        let cut = cmd.char_indices().take_while(|(i, _)| *i < CMD_MAX - 1).last();
        let end = cut.map(|(i, c)| i + c.len_utf8()).unwrap_or(0);
        s.clear();
        let _ = s.push_str(&cmd[..end]);
    }
    CMD_CH.try_send(s).is_ok()
}

/// 等一条结果（Web 侧用，带超时由调用方负责）
pub async fn take_result() -> Result {
    RES_CH.receive().await
}
