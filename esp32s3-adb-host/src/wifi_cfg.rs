//! 板子自身 WiFi 热点的 SSID / 密码运行时配置。
//!
//! 默认密码 `12345678` 太弱，任何人都能连上来操作手机，所以允许在 Web 上改。
//!
//! **生效方式**：改完立刻用 `WifiController::set_config()` 重启 AP，
//! 已连接的客户端会掉线，需要用新密码重连。
//!
//! **持久性**：密码存在 RAM 里，掉电/重启后回到 `DEFAULT_PASS`。
//! 要真正持久化需要 NVS 分区读写，当前没接这条路 —— README 里已注明。
//!
//! WPA2 要求密码 8..63 字节；少于 8 字节直接拒绝，不允许退化成开放热点。

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use heapless::String;

/// 热点名（改这个会影响手机端保存的网络，所以暂时固定）
pub const SSID: &str = "adb-host";
/// 出厂默认密码。首次开机、或掉电重启后用它。
pub const DEFAULT_PASS: &str = "12345678";

pub const PASS_MAX: usize = 64;

pub type Pass = String<PASS_MAX>;

/// 当前生效的密码。
struct Cfg {
    pass: Pass,
}

static CFG_LOCK: critical_section::Mutex<core::cell::RefCell<Cfg>> =
    critical_section::Mutex::new(core::cell::RefCell::new(Cfg {
        pass: Pass::new(),
    }));

/// 申请重启 AP 的通道：Web 侧 send 新配置，`wifi_hold_task` 收到后 apply。
pub static APPLY_CH: Channel<CriticalSectionRawMutex, Pass, 2> = Channel::new();

/// 是否已经改过密码（仅供 Web 显示「非默认」提示）
pub static CHANGED: AtomicBool = AtomicBool::new(false);

/// 开机时写入默认密码。
pub fn init_default() {
    critical_section::with(|cs| {
        let mut c = CFG_LOCK.borrow(cs).borrow_mut();
        c.pass.clear();
        let _ = c.pass.push_str(DEFAULT_PASS);
    });
}

/// 读出当前密码。
pub fn current_into(out: &mut Pass) {
    out.clear();
    critical_section::with(|cs| {
        let c = CFG_LOCK.borrow(cs).borrow();
        let _ = out.push_str(c.pass.as_str());
    });
}

/// 校验新密码。返回 Err 说明不合法，附中文原因。
///
/// WPA2-PSK 的硬性要求是 8..63 个可打印 ASCII 字符；
/// 这里额外拒绝引号和反斜杠，避免将来拼进 shell 命令时出问题。
pub fn validate(pass: &str) -> Result<(), &'static str> {
    let n = pass.len();
    if n < 8 {
        return Err("密码至少 8 位");
    }
    if n > 63 {
        return Err("密码最长 63 位");
    }
    if !pass.is_ascii() {
        return Err("只能用英文/数字/符号");
    }
    if pass
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b == b'\'' || b == b'"' || b == b'\\')
    {
        return Err("不能含引号、反斜杠或控制字符");
    }
    Ok(())
}

/// 写入内存并通过通道请求重启 AP。调用前必须先 `validate`。
pub fn request_apply(pass: &str) {
    critical_section::with(|cs| {
        let mut c = CFG_LOCK.borrow(cs).borrow_mut();
        c.pass.clear();
        let _ = c.pass.push_str(pass);
    });
    CHANGED.store(pass != DEFAULT_PASS, Ordering::Relaxed);
    let mut p: Pass = Pass::new();
    let _ = p.push_str(pass);
    // 通道满说明已有一个待处理请求，丢新的也无所谓（下一次会重新读 CFG）
    let _ = APPLY_CH.try_send(p);
}
