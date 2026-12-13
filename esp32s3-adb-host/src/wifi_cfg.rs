//! 板子自身 WiFi 热点的 SSID / 密码，持久化到 NVS。
//!
//! 默认密码 `12345678` 太弱，允许在 Web 上改，改完写进 flash，掉电不丢。
//!
//! **恢复出厂密码**：开机时按住 BOOT 键（GPIO0）约 3 秒，
//! 会清掉 NVS 里的密码并回到 `DEFAULT_PASS`。这是 ESP 系列常见的
//! 「按键恢复出厂设置」做法 —— RST 键本身只是硬件复位，无法与其他上电区分，
//! 所以用 BOOT 键做长按检测。
//!
//! **生效方式**：改完立刻用 `WifiController::set_config()` 重启 AP，
//! 已连接的客户端会掉线，需要用新密码重连。
//!
//! WPA2 要求密码 8..63 字节；少于 8 字节直接拒绝，不允许退化成开放热点。

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use esp_println::println;
use heapless::String;

/// 热点名（改这个会影响手机端保存的网络，所以暂时固定）
pub const SSID: &str = "adb-host";
/// 出厂默认密码。首次开机、或长按 BOOT 键恢复出厂后用它。
pub const DEFAULT_PASS: &str = "12345678";

/// NVS 命名空间与键名（各 ≤15 字符），编译期转成 Key。
const NS_KEY: esp_nvs::Key = esp_nvs::Key::from_array(b"adbhost");
const PASS_KEY: esp_nvs::Key = esp_nvs::Key::from_array(b"wifi_pass");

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

/// 申请重启 AP 的通道：Web 侧 send 新密码，`wifi_hold_task` 收到后 apply。
pub static APPLY_CH: Channel<CriticalSectionRawMutex, Pass, 2> = Channel::new();

/// 是否已经从默认密码改成过别的（Web 上显示「非默认」提示）
pub static CHANGED: AtomicBool = AtomicBool::new(false);

/// 全局持有一份 NVS 句柄，Web 改密码时写 flash。
/// esp-nvs 的 get/set 都要 `&mut`，所以用临界区包住，避免并发访问。
type NvsHandle = esp_nvs::Nvs<esp_storage::FlashStorage<'static>>;

static NVS: critical_section::Mutex<core::cell::RefCell<Option<NvsHandle>>> =
    critical_section::Mutex::new(core::cell::RefCell::new(None));

/// 从 NVS 读出密码并写入内存，同时把句柄存起来给后续写入用。
pub fn install(nvs: NvsHandle) {
    let mut nvs = nvs;
    let ns = NS_KEY;
    let key = PASS_KEY;

    let loaded: Option<alloc::string::String> = match nvs.get::<alloc::string::String>(&ns, &key) {
        Ok(s) if validate(&s).is_ok() => Some(s),
        Ok(_) => {
            println!("[wifi] NVS 里的密码不合法，用默认值");
            None
        }
        Err(_) => None,
    };

    let pass = loaded.as_deref().unwrap_or(DEFAULT_PASS);
    set_mem(pass);
    CHANGED.store(pass != DEFAULT_PASS, Ordering::Relaxed);
    println!(
        "[wifi] 密码来源={} 长度={}",
        if loaded.is_some() { "NVS" } else { "默认" },
        pass.len()
    );

    critical_section::with(|cs| {
        *NVS.borrow(cs).borrow_mut() = Some(nvs);
    });
}

/// 没有 NVS 时（打开失败）走这条路，用默认密码，改密码也无法持久化。
pub fn load_default() {
    set_mem(DEFAULT_PASS);
    CHANGED.store(false, Ordering::Relaxed);
    println!("[wifi] 密码来源=默认（NVS 不可用，修改不会持久化）长度={}", DEFAULT_PASS.len());
}

fn set_mem(pass: &str) {
    critical_section::with(|cs| {
        let mut c = CFG_LOCK.borrow(cs).borrow_mut();
        c.pass.clear();
        let _ = c.pass.push_str(pass);
    });
}

/// 把密码写进 NVS。没有句柄时返回 false（本次仅内存生效）。
fn persist(pass: &str) -> bool {
    let ns = NS_KEY;
    let key = PASS_KEY;
    critical_section::with(|cs| {
        let mut slot = NVS.borrow(cs).borrow_mut();
        match slot.as_mut() {
            Some(nvs) => match nvs.set(&ns, &key, pass) {
                Ok(()) => true,
                Err(e) => {
                    println!("[wifi] 写 NVS 失败：{:?}", e);
                    false
                }
            },
            None => false,
        }
    })
}

/// 清掉 NVS 里的密码（恢复出厂）。
pub fn erase_in_nvs(nvs: &mut NvsHandle) {
    let ns = NS_KEY;
    match nvs.purge_all(&ns) {
        Ok(()) => println!("[wifi] 已清除 NVS 密码，恢复出厂值"),
        Err(e) => println!("[wifi] 删除 NVS 密码失败：{:?}", e),
    }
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
/// WPA2-PSK 的硬性要求是 8..63 个可打印 ASCII 字符，默认密码 `12345678`
/// 正好 8 位。额外拒绝引号和反斜杠，避免将来拼进 shell 命令时出问题。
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

/// 更新内存里的密码、写进 NVS，并请求重启 AP。调用前必须先 `validate`。
pub fn request_apply(pass: &str) {
    set_mem(pass);
    CHANGED.store(pass != DEFAULT_PASS, Ordering::Relaxed);
    if persist(pass) {
        println!("[wifi] 新密码已写入 NVS（掉电不丢）");
    } else {
        println!("[wifi] 新密码只存内存，重启后恢复默认");
    }
    let mut p: Pass = Pass::new();
    let _ = p.push_str(pass);
    // 通道满说明已有待处理请求，丢弃新的即可（下次会重新读 CFG）
    let _ = APPLY_CH.try_send(p);
}
