//! 手机热点监控：检测热点是否开启，没开就打开通话界面，交给手机里的自动任务去开热点。
//!
//! 检测：只认 ap0 / swlan0 这类 SoftAP 接口。
//!   wlan1 是 STA（客户端 WiFi）接口，连路由器时一直存在，
//!   不能用来判断热点 —— 用它会把「热点已关」误判成「已开」，
//!   从而永远不触发开热点动作。
//!
//!   为什么不用 ip link：实测在小米上由 adbd shell 执行会报
//!   request send failed: Permission denied（netlink 受 SELinux 限制），
//!   读取恒失败；/proc/net/dev 是纯文件读，不受此限制。
//!
//! 开启：am start -a android.intent.action.DIAL
//!   直接开热点的路（cmd wifi start-softap）被签名权限锁死：
//!   WifiServiceImpl.enforceNetworkStackPermission() 要求
//!   MAINLINE_NETWORK_STACK，shell(2000) 拿不到；start-lohs 在入口就被拒。
//!   所以改为打开通话界面，由手机里已配好的自动任务去开热点。
//!
//! 监控开关由 Web 的 /hotspot 控制，状态放在本模块的原子变量里。

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};

use esp_println::println;

use crate::bridge;

/// 热点接口是否在跑（最近一次检测结果）
pub static HOTSPOT_ON: AtomicBool = AtomicBool::new(false);
/// 是否启用「检测 + 自动开启」。Web 上可开关。
pub static HOTSPOT_AUTO: AtomicBool = AtomicBool::new(true);
/// 最近一次动作：0=未检测 1=已在跑 2=已自动开启 3=开启失败 4=ADB 不可用
pub static HOTSPOT_STATE: AtomicU8 = AtomicU8::new(0);
/// 累计自动开启次数
pub static HOTSPOT_FIXED: AtomicU32 = AtomicU32::new(0);
/// 累计检测轮数
pub static HOTSPOT_CHECKS: AtomicU32 = AtomicU32::new(0);
/// Web 点了「立即检测」：置位后监控任务立刻跑一轮（而不是等 30 秒周期）。
pub static HOTSPOT_KICK: AtomicBool = AtomicBool::new(false);

/// 最近一次动作的简短说明，供 Web 排查。用临界区守护的固定缓冲，
/// 避免 `static mut` 和额外加锁开销。
struct LastMsg {
    buf: [u8; 160],
    len: usize,
}

static LAST_LOCK: critical_section::Mutex<core::cell::RefCell<LastMsg>> =
    critical_section::Mutex::new(core::cell::RefCell::new(LastMsg {
        buf: [0u8; 160],
        len: 0,
    }));

pub fn last_message_into(out: &mut heapless::String<192>) {
    out.clear();
    critical_section::with(|cs| {
        let s = LAST_LOCK.borrow(cs).borrow();
        if let Ok(t) = core::str::from_utf8(&s.buf[..s.len]) {
            let _ = out.push_str(t);
        }
    });
}

fn set_message(s: &str) {
    critical_section::with(|cs| {
        let mut m = LAST_LOCK.borrow(cs).borrow_mut();
        let bytes = s.as_bytes();
        let n = core::cmp::min(bytes.len(), m.buf.len());
        m.buf[..n].copy_from_slice(&bytes[..n]);
        m.len = n;
    });
}

/// 最近一次检测命令的原始输出（给 Web 展示，不翻译）。
pub fn last_raw_into(out: &mut heapless::String<256>) {
    out.clear();
    critical_section::with(|cs| {
        let s = RAW_LOCK.borrow(cs).borrow();
        if let Ok(t) = core::str::from_utf8(&s.buf[..s.len]) {
            let _ = out.push_str(t);
        }
    });
}

/// 原始输出缓冲（比 LastMsg 大，检测返回可能有多行）。
struct RawMsg {
    buf: [u8; 256],
    len: usize,
}

static RAW_LOCK: critical_section::Mutex<core::cell::RefCell<RawMsg>> =
    critical_section::Mutex::new(core::cell::RefCell::new(RawMsg {
        buf: [0u8; 256],
        len: 0,
    }));

fn set_raw(s: &str) {
    critical_section::with(|cs| {
        let mut m = RAW_LOCK.borrow(cs).borrow_mut();
        let bytes = s.as_bytes();
        let n = core::cmp::min(bytes.len(), m.buf.len());
        m.buf[..n].copy_from_slice(&bytes[..n]);
        m.len = n;
    });
}

/// 检测命令：只有热点（SoftAP）接口才算「已开」，就这一条，不做兜底。
///
/// 加上 `ip` / `cmd wifi status` 兜底会在两类场景下给出互相矛盾的结论：
/// 页面上手动执行同一条 grep 得到「无输出」，后台却因为兜底命中了
/// `mSoftApState: 13` 而报 ON —— 两边结果不一致，排查时极易误判。
///
/// `ap0` / `swlan0` 是热点接口；`wlan1` 是 STA 客户端接口，连路由器时一直存在，
/// 不能作为判断依据（用它会把「热点已关」误判成「已开」）。
const DETECT_CMD: &str = "cat /proc/net/dev | grep -oE '^[ ]*(ap0|swlan0):'; echo ---END---";

/// 打开通话界面（拨号盘）。
///
/// 思路：不直接调热点接口（那条路被 MAINLINE_NETWORK_STACK 签名权限锁死），
/// 而是打开拨号盘，交由手机里已配好的自动任务去开热点。
/// 拨号 Intent 是普通 Activity 启动，shell 完全有权发送，不需要签名权限。
///
/// 用 `ACTION_DIAL`（只填充号码、不直接拨打）而不是 `ACTION_CALL`：
/// 后者在不给 `CALL_PHONE` 权限时会抛 SecurityException，
/// 而且真的拨出去会产生通话记录。`DIAL` 只是把界面打开、号码填好，
/// 用户不按拨号键就不会有事。
///
/// 号码用 `*#*#4636#*#*`（系统测试菜单）？不要 —— 那会跳进工程菜单。
/// 这里用空号码，只负责把通话界面拉起来。
const CALL_CMD: &str = "am start -a android.intent.action.DIAL -f 0x10000000 2>&1 | head -3; echo DONE";


/// 跑一条命令并把输出取回来，超时 8 秒。
async fn run(cmd: &str) -> Option<bridge::InternalText> {
    let id = bridge::submit_internal(cmd);
    if id == 0 {
        return None;
    }
    // 「执行中」标记由 main 的 ADB 会话在取到 job 后写入（见 job.internal 分支），
    // 这里只负责等结果，避免和会话线程抢着写同一个槽。
    for _ in 0..40 {
        embassy_time::Timer::after(embassy_time::Duration::from_millis(200)).await;
        if let Some(t) = bridge::take_internal(id) {
            return Some(t);
        }
    }
    None
}

/// 检测一次：`/proc/net/dev`（或兜底路径）里出现热点接口就算已开。
///
/// 日志直接打印命令的原始返回，不翻译成中文 —— 排查时要看的就是原文。
pub async fn detect() -> Option<bool> {
    let out = run(DETECT_CMD).await?;
    HOTSPOT_CHECKS.fetch_add(1, Ordering::Relaxed);
    println!("[hotspot] detect raw: {:?}", out.as_str());
    set_raw(out.as_str());
    let low = out.to_ascii_lowercase();

    // 只有 ap0 / swlan0 是热点（SoftAP）接口。
    //
    // **wlan1 不能算**：它是 STA（客户端 WiFi）接口，手机连着路由器时一直存在，
    // 拿它判断会把「热点已关」误判成「已开」，从而永远不触发开热点动作。
    // 也不再参考 `mSoftApState: 13`：那条兜底会和页面上的 grep 结论不一致。
    let hit = ["ap0", "swlan0"]
        .iter()
        .find(|n| low.contains(**n))
        .copied();

    if let Some(iface) = hit {
        println!("[hotspot] detect => ON (iface={})", iface);
        HOTSPOT_ON.store(true, Ordering::Relaxed);
        set_message("on");
        return Some(true);
    }

    // 没命中：区分「命令失败」和「确实没开」
    let broken = low.contains("permission denied")
        || low.contains("no such file")
        || low.contains("not found")
        || low.contains("inaccessible");
    if broken {
        println!("[hotspot] detect => ERROR");
        set_message(out.as_str());
        HOTSPOT_ON.store(false, Ordering::Relaxed);
        return None;
    }
    println!("[hotspot] detect => OFF");
    HOTSPOT_ON.store(false, Ordering::Relaxed);
    set_message("off");
    Some(false)
}

/// 检测 + 需要时开启。返回最终是否认为热点开着。
pub async fn check_and_fix() -> bool {
    if !bridge::is_ready() {
        HOTSPOT_STATE.store(4, Ordering::Relaxed);
        set_message("ADB 未就绪");
        return false;
    }
    match detect().await {
        Some(true) => {
            HOTSPOT_STATE.store(1, Ordering::Relaxed);
            true
        }
        Some(false) => {
            // 关了自动开启就只检测，不动手机
            if !HOTSPOT_AUTO.load(Ordering::Relaxed) {
                HOTSPOT_STATE.store(1, Ordering::Relaxed);
                return false;
            }

            // 打开通话界面，交给手机里已配好的自动任务去开热点。
            //
            // 为什么不直接开：`cmd wifi start-softap` 在 Android 14 上会被
            // `WifiServiceImpl.enforceNetworkStackPermission()` 拦
            // （需要 MAINLINE_NETWORK_STACK，签名级，shell(2000) 拿不到），
            // `start-lohs` 更早，入口直接拒绝。拨号 Intent 则是 shell 可用的。
            println!("[hotspot] 未开，执行: {}", CALL_CMD);
            let out = match run(CALL_CMD).await {
                Some(o) => o,
                None => {
                    println!("[hotspot] call => NO_RESPONSE");
                    set_message("no response");
                    HOTSPOT_STATE.store(3, Ordering::Relaxed);
                    return false;
                }
            };
            println!("[hotspot] call raw: {:?}", out.as_str());
            let low = out.to_ascii_lowercase();
            // 成功判据：出现 `Starting: Intent`（am start 成功输出），
            // 且没有异常/权限错误。末尾的完成行可能被 4096 截断，不能强求。
            let has_start = low.contains("starting: intent");
            let failed = low.contains("exception")
                || low.contains("permission denied")
                || low.contains("securityexception")
                || low.contains("error:")
                || low.contains("does not exist")
                || low.contains("unable to find");
            if failed || !has_start {
                println!("[hotspot] call => FAILED");
                set_message(out.as_str());
                HOTSPOT_STATE.store(3, Ordering::Relaxed);
                false
            } else {
                println!("[hotspot] call => OK");
                set_message("ok");
                HOTSPOT_FIXED.fetch_add(1, Ordering::Relaxed);
                HOTSPOT_STATE.store(2, Ordering::Relaxed);
                // 乐观置为已开，但下一轮检测会收敛成真实状态
                HOTSPOT_ON.store(true, Ordering::Relaxed);
                true
            }
        }
        None => {
            println!("[hotspot] detect => NO_RESPONSE");
            HOTSPOT_STATE.store(4, Ordering::Relaxed);
            set_message("no response");
            false
        }
    }
}

/// 周期性监控：每 5 秒醒来一次，只有在以下任一条件满足时才真正下发命令：
///   - 距上次检测满 30 秒
///   - Web 点了「立即检测」（`HOTSPOT_KICK`）
#[embassy_executor::task]
pub async fn monitor_task() {
    let mut last = 0u64;
    loop {
        embassy_time::Timer::after(embassy_time::Duration::from_secs(5)).await;
        let now = embassy_time::Instant::now().as_secs();
        let kicked = HOTSPOT_KICK.swap(false, Ordering::AcqRel);
        // 关掉自动监控后，只有用户点「立即检测」才跑一轮
        if !kicked && !HOTSPOT_AUTO.load(Ordering::Relaxed) {
            continue;
        }
        if !kicked && now.saturating_sub(last) < 30 {
            continue;
        }
        last = now;
        let on = check_and_fix().await;
        println!(
            "[hotspot] result: on={} state={} checks={} fixed={} msg={:?}",
            on,
            HOTSPOT_STATE.load(Ordering::Relaxed),
            HOTSPOT_CHECKS.load(Ordering::Relaxed),
            HOTSPOT_FIXED.load(Ordering::Relaxed),
            {
                let mut m: heapless::String<192> = heapless::String::new();
                last_message_into(&mut m);
                m
            }
        );
    }
}
