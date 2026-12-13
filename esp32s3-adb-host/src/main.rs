//! ESP32-S3 自己当 ADB host：直连安卓手机，完成 CNXN + RSA 认证，
//! 通过 **手机热点 + 网页** 远程执行任意 `shell:` 命令。
//!
//! 与 `esp32s3-adb-proxy` 的区别：那个项目只做 USB bulk <-> TCP 转发，
//! ADB 协议由 PC 上的 adb 客户端跑；本固件在板子上跑完整 ADB host 协议。
//!
//! 工作方式：
//!   1. 板子起一个 WiFi AP（默认 SSID `adb-host` / 密码 `12345678`）
//!   2. 手机或电脑连上这个热点，浏览器打开 http://192.168.4.1
//!   3. 在网页里输入 adb shell 命令，板子通过 USB OTG 发给手机并回显结果
//!
//! 硬件 / 接线：
//!   - 板载「USB / OTG」Type-C 口的 D+/D- 就是 GPIO20/19，直接可用
//!   - 因 CC 下拉的角色问题，中间需要一个 USB-A 母座（OTG 转接头），
//!     或直接用带外部供电的 USB Hub；Hub 下游由固件自动遍历
//!   - 手机侧 VBUS 必须有外部 5V（hub 供电口即可），且与开发板共地
//!   - 开发板用「UART / COM」那个口插 PC 供电 + 烧录 + 看日志
//!   - host 模式占用 GPIO19/20，USB-Serial-JTAG 会消失，日志走 UART0 -> CH343
//!
//! 首次连接：手机会弹「允许 USB 调试吗」，勾选「一律允许」并确定。
//! 之后 adbd 记住这把专用 key，重启也不用再点。

#![no_std]
#![no_main]

extern crate alloc;

mod adb_wire;
mod adbkey;
mod bridge;
mod enumerate;
mod hotspot;
mod wifi_cfg;
mod net;
mod usb_host;
mod web;

use alloc::{vec, vec::Vec};
use embassy_net::{Config as NetConfig, Runner, Stack, StackResources};
use embassy_time::{Duration, Timer};
use embassy_usb_driver::{
    host::{pipe, DeviceEvent, UsbHostAllocator, UsbHostController, UsbPipe},
    Direction, EndpointAddress, EndpointInfo, EndpointType,
};
use embassy_usb_synopsys_otg::host::OtgHost;
use esp_backtrace as _;
use esp_bootloader_esp_idf::esp_app_desc;
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::interrupt::software::SoftwareInterruptControl;
use esp_hal::rng::Rng;
use esp_hal::timer::timg::TimerGroup;
use esp_println::println;
use esp_radio::wifi::ap::AccessPointConfig;
use esp_radio::wifi::{AuthenticationMethod, Config as WifiConfig, ControllerConfig};

esp_app_desc!();

macro_rules! mk_static {
    ($t:ty, $val:expr) => {{
        static STATIC_CELL: static_cell::StaticCell<$t> = static_cell::StaticCell::new();
        #[deny(unused_attributes)]
        let x = STATIC_CELL.uninit().write($val);
        x
    }};
}

// ---------------------------------------------------------------------------
// 要改的只有这几项
// ---------------------------------------------------------------------------
// 热点名 / 默认密码在 `wifi_cfg` 里（SSID / DEFAULT_PASS），密码可在 Web 上改。

/// 认证通过后先跑一条命令，顺便验证链路（留空则跳过）
const BOOT_COMMAND: &str = "getprop ro.product.model";

/// NVS 分区参数，与分区表里的 `nvs` 段一致：
/// `[wifi] boot:  0 nvs WiFi data 01 02 00009000 00006000`
const NVS_OFFSET: usize = 0x9000;
const NVS_SIZE: usize = 0x6000;

/// true = 用 GPIO4 驱动 P-MOS 开 VBUS；false = 外部 5V 常供（推荐）
const VBUS_SWITCHED: bool = false;
// ---------------------------------------------------------------------------

impl adb_wire::session::TokenSigner for adbkey::AdbKey {
    fn sign(&self, token: &[u8]) -> Result<Vec<u8>, &'static str> {
        // 打印 token 便于和 PC 上的 `openssl dgst -sha1 -sign` 对照复算，
        // 排查「签名算错」还是「USB 传输丢字节」时非常有用。
        let thex: alloc::string::String =
            token.iter().map(|b| alloc::format!("{:02x}", b)).collect();
        println!("[sig] token={}", thex);
        self.sign_token(token)
    }
}

#[esp_rtos::main]
async fn main(spawner: embassy_executor::Spawner) -> ! {
    // RSA-2048 签名 + WiFi 驱动 + 协议栈缓冲 + HTTP 收发，全都要堆。
    // 注意：S3 内部只有 512KB SRAM，WiFi 静态缓冲吃掉一大块后，堆给到
    // 300KB 会直接链接失败（stack.x location counter backwards）。
    // 200KB 是实测能同时扛住「WiFi AP + USB host + RSA 签名 + HTTP」的值。
    esp_alloc::heap_allocator!(size: 200 * 1024);

    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_int = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_int.software_interrupt0);

    // esp-hal 的 Usb guard：打开 USB0 外设时钟并解除复位。
    // 必须在 usb_host::init() 之前创建，且保持存活到程序结束（main -> ! 不会 drop），
    // 否则 DWC2 寄存器不可访问，host 驱动会永远等不到设备连接事件。
    let _usb_clock_guard =
        esp_hal::otg_fs::Usb::new(peripherals.USB0, peripherals.GPIO20, peripherals.GPIO19);

    println!("=== ESP32-S3 ADB host + Web 控制台 ===");

    // ---------- USB OTG 必须先于 WiFi 初始化 ----------
    // 实测：如果先 `esp_radio::wifi::new()` 再 `usb_host::init()`，DWC2 的
    // HPRT 读出来是全 0（寄存器根本不可访问），手机插上永远没反应。
    // WiFi 初始化会重配时钟树/PHY，把 USB0 外设时钟关掉，之后 init() 再
    // 打开也无效。所以这里把 OTG host 的初始化提到 WiFi 之前。
    let instance = if VBUS_SWITCHED {
        let mut vbus = Output::new(peripherals.GPIO4, Level::Low, OutputConfig::default());
        usb_host::init(Some(&mut vbus))
    } else {
        usb_host::init(None)
    };
    let mut host = OtgHost::new(instance);
    let alloc = host.allocator();
    // host 必须活到程序结束：它持有 DWC2 的通道状态和 Waker 列表。
    // 现在主循环只靠 HPRT 轮询，不再调用 host 的方法，但绝不能 drop。
    let _ = &mut host;
    println!(
        "[usb] OTG host 已启动，HPRT={:#010x} GSNPSID={:#010x}",
        usb_hprt(),
        usb_gsnpsid()
    );
    println!("[usb] 等待手机插入");
    if usb_hprt() & 1 == 0 {
        println!("[usb] 提示：HPRT.conn=0 —— 手机侧 VBUS 可能没供电，");
        println!("[usb]       或手机没接在「带供电 hub / USB-A 母座」上（CC 下拉会角色反转）");
    }

    // ---------- WiFi AP + 网络栈 ----------
    // USB OTG 用 GPIO19/20，WiFi 走射频，两者不冲突。

    // 热点密码持久化在 NVS 里（分区表里 nvs 段，偏移 0x9000 / 24KB）。
    // 读出来才能拿它启动 AP，所以必须在 `esp_radio::wifi::new()` 之前完成。
    //
    // 恢复出厂：开机时按住 BOOT 键（GPIO0）约 3 秒，清掉 NVS 里的密码。
    // RST 键只是硬件复位、与其他上电无法区分，所以用 BOOT 键做长按检测。
    let mut boot_pass: wifi_cfg::Pass = wifi_cfg::Pass::new();
    {
        let mut nvs = match esp_nvs::Nvs::new(
            NVS_OFFSET,
            NVS_SIZE,
            esp_storage::FlashStorage::new(peripherals.FLASH),
        ) {
            Ok(n) => Some(n),
            Err(e) => {
                println!("[wifi] NVS 打开失败（{:?}），本次用默认密码", e);
                None
            }
        };

        // BOOT 键按住不放 -> 恢复出厂密码
        let boot_btn = Input::new(peripherals.GPIO0, InputConfig::default().with_pull(Pull::Up));
        if boot_btn.is_low() {
            println!("[wifi] 检测到 BOOT 键按下，等 3 秒确认是否恢复出厂…");
            Timer::after(Duration::from_secs(3)).await;
            if boot_btn.is_low() {
                println!("[wifi] BOOT 键仍按着 -> 清除 NVS 密码，恢复出厂值");
                if let Some(n) = nvs.as_mut() {
                    wifi_cfg::erase_in_nvs(n);
                }
            } else {
                println!("[wifi] 已松开，按正常启动");
            }
        }

        match nvs {
            Some(n) => wifi_cfg::install(n),
            None => wifi_cfg::load_default(),
        }
    }
    wifi_cfg::current_into(&mut boot_pass);

    let ap_config = AccessPointConfig::default()
        .with_ssid(alloc::string::String::from(wifi_cfg::SSID))
        .with_password(alloc::string::String::from(boot_pass.as_str()))
        .with_channel(6)
        .with_auth_method(AuthenticationMethod::Wpa2Personal)
        .with_max_connections(4);

    let radio_cfg =
        ControllerConfig::default().with_initial_config(WifiConfig::AccessPoint(ap_config));
    let (controller, interfaces) = match esp_radio::wifi::new(peripherals.WIFI, radio_cfg) {
        Ok(v) => v,
        Err(e) => {
            println!("[wifi] 初始化失败：{:?}", e);
            loop {
                Timer::after(Duration::from_secs(1)).await;
            }
        }
    };

    let rng = Rng::new();
    let seed = ((rng.random() as u64) << 32) | rng.random() as u64;

    let net_config = NetConfig::ipv4_static(embassy_net::StaticConfigV4 {
        address: embassy_net::Ipv4Cidr::new(net::GW_IP, net::GW_PREFIX),
        gateway: None,
        dns_servers: heapless::Vec::new(),
    });

    let (stack, runner) = embassy_net::new(
        interfaces.access_point,
        net_config,
        mk_static!(StackResources<6>, StackResources::<6>::new()),
        seed,
    );

    println!(
        "[wifi] AP 已启动: SSID={} 密码={} 字节（可在 http://{} 上修改）",
        wifi_cfg::SSID,
        boot_pass.len(),
        net::GW_IP
    );
    println!("[wifi] 浏览器打开 http://{}", net::GW_IP);

    // 打开 AP 相关事件，这样串口能看到「有没有设备连上来」，
    // 排查「搜不到热点 / 连上没反应」时全靠这些日志。
    {
        use esp_radio::wifi::event::{enable_wifi_events, WifiEvent};
        enable_wifi_events(
            WifiEvent::AccessPointStart
                | WifiEvent::AccessPointStop
                | WifiEvent::AccessPointStationConnected
                | WifiEvent::AccessPointStationDisconnected,
        );
    }

    // controller 必须一直活着，否则 WiFi 会停（参考 esp32s3-fou-ap 的做法：
    // 把 controller 交给常驻任务持有）。这里用一个只等待的任务钉住它。
    spawner.spawn(wifi_hold_task(controller).expect("spawn wifi_hold"));
    spawner.spawn(net_task(runner).expect("spawn net_task"));
    spawner.spawn(dhcp_task(stack).expect("spawn dhcp"));
    spawner.spawn(web::web_task(stack).expect("spawn http"));
    spawner.spawn(net_monitor_task(stack).expect("spawn net_monitor"));
    spawner.spawn(hotspot::monitor_task().expect("spawn hotspot_monitor"));

    // ---------- ADB host ----------
    let key = match adbkey::AdbKey::from_der(include_bytes!("../keys/adbkey.der")) {
        Ok(k) => k,
        Err(e) => {
            println!("[key] {}", e);
            loop {
                Timer::after(Duration::from_secs(1)).await;
            }
        }
    };
    println!("[key] RSA-2048 host key 已加载");
    // WiFi 起来后再确认一次 USB 是否还活着（前后对比，验证上面的顺序是否有效）
    println!("[usb] WiFi 就绪后 HPRT={:#010x}", usb_hprt());

    // 跟踪上一次是否检测到设备，用于在「拔出」那一刻做一次端口清理
    let mut was_connected = false;
    // 根设备（直连手机或 Hub）是否已经由驱动完成过 bus reset。只拔插 Hub
    // 下游手机时根 Hub 不会产生新的 Connected 事件，不能再次 await 它。
    let mut root_initialized = false;
    let mut root_mps = None;
    // 轮询计数，仅用于周期性心跳日志
    let mut poll_count: u32 = 0;

    loop {
        // 【重要】端口复位、bus reset、等 ENABLED 这些**全部由驱动负责**：
        // `wait_for_device_event()` 内部会在检测到连接后自动做完整的 bus reset
        // （见 embassy-usb-synopsys-otg 的 host.rs，Connected 分支先调用
        // `bus_reset()` 再等 PORT_EVENT_ENABLED）。
        //
        // 之前我在这里手动改 HPRT 做端口复位，结果把驱动状态机搞坏了：
        // 端口看着 ena=1，但驱动内部的 port_waker / port_event 没被正确推进，
        // 后面读描述符永远不返回 —— 现象就是「复位成功但枚举卡死」。
        //
        // 所以这里**只负责判断有没有设备**，复位交给驱动。
        // 用 HPRT 轮询判「拔出」是安全的（只读，不改状态）。
        let hprt = usb_hprt();
        if hprt & 1 == 0 {
            root_initialized = false;
            // 设备真的拔掉了：连地址 1 和它的 ep0 MPS 一起作废。
            // 以前只把 root_initialized 置 false 而留着 root_mps，下次插入
            // enumerate_adb() 会直接复用旧 MPS 分配控制管道；快速拔插导致
            // conn=0 没被采样到时更是连 SET_ADDRESS 都跳过，读描述符必失败。
            root_mps = None;
            // 上一个 ADB 连接已经结束，释放公钥额度，重插后可重新弹授权框。
            adb_wire::session::allow_reprompt_publickey();
            if was_connected {
                println!("[usb] 设备已拔出，等待重新插入");
                was_connected = false;
            }
            poll_count = poll_count.wrapping_add(1);
            if poll_count % 10 == 0 {
                println!("[usb] 轮询中 HPRT={:#010x} conn=0（等待插入）", hprt);
            }
            // 这里不能用 with_timeout 去取消 wait_for_device_event：
            // 取消会把驱动登记的 waker 留在表里，反复几次驱动就卡死了。
            // 改为「等事件」和「短睡」交替：每次只等一小会儿是安全的，
            // 因为驱动把连接事件存在 port_event 原子变量里（Acquire 读），
            // future 被 drop 不会丢事件。
            Timer::after(Duration::from_millis(300)).await;
            continue;
        }
        was_connected = true;

        // 快速拔插可能没采样到 conn=0，但重新插入后端口需重新使能。
        if !root_initialized || hprt & (1 << 2) == 0 {
            root_initialized = false;
            root_mps = None;
            println!(
                "[usb] 检测到设备 conn=1（HPRT={:#010x}），交给驱动做 bus reset",
                hprt
            );

            // 让驱动完成 bus reset + 等 ENABLED，再开始枚举。根 Hub 已经初始化后，
            // 只拔插下游手机不会再触发这里的事件，后续轮次会直接复用 Hub。
            match host.wait_for_device_event().await {
                DeviceEvent::Connected(_speed) => {
                    root_initialized = true;
                    println!("[usb] bus reset 完成，设备就绪");
                }
                DeviceEvent::Disconnected => {
                    println!("[usb] 设备在复位过程中被拔出");
                    was_connected = false;
                    continue;
                }
                DeviceEvent::Overcurrent => {
                    println!("[usb] VBUS 过流，检查供电");
                    Timer::after(Duration::from_secs(1)).await;
                    continue;
                }
                _ => continue,
            }
        } else {
            println!("[usb] 根设备仍在线，直接重扫下游设备");
        }

        let mut attempts = 0u32;
        loop {
            match enumerate::enumerate_adb(&alloc, &mut root_mps).await {
                Ok(iface) => {
                    let port = iface.hub_port;
                    let run_result = run(&alloc, iface, root_mps, &key).await;
                    bridge::set_ready(false);
                    // run() 返回 = 这条 ADB 连接结束了（拔插 / 长时间无响应 /
                    // 认证失败重枚举）。复位公钥标记，让下一次连接能重新发
                    // RSAPUBLICKEY；否则重插后只会在 TOKEN 循环里空转。
                    adb_wire::session::allow_reprompt_publickey();
                    match run_result {
                        Ok(()) => break,
                        Err(e) => println!("[adb] 会话结束：{}", e),
                    }
                    // 设备已经拔掉了就别再对着空端口重试枚举，
                    // 直接回外层等下一次插入（外层会先做端口复位）。
                    if !usb_root_active() {
                        println!("[usb] 设备已不在，回到等待状态");
                        root_initialized = false;
                        root_mps = None;
                        break;
                    }
                    // 下游端口失效时重新拉起 hub 端口，再枚举一次
                    attempts += 1;
                    if attempts > 3 || port == 0 {
                        break;
                    }
                    if let Err(e2) =
                        enumerate::revive_hub_port(&alloc, enumerate::DEV_ADDR, port).await
                    {
                        println!("[usb] 重新拉起端口失败：{}", e2);
                        break;
                    }
                    Timer::after(Duration::from_millis(300)).await;
                }
                Err(e) => {
                    println!("[usb] 枚举失败：{}", e);
                    // 频繁握手后 adbd 会短暂不稳（描述符/SET_CONFIGURATION 失败），
                    // 多试几轮通常能恢复，别一次失败就放弃。
                    attempts += 1;
                    if attempts > 6 {
                        break;
                    }
                    // 设备可能已经拔掉了，别再对着空端口反复折腾
                    if !usb_root_active() {
                        println!("[usb] 枚举失败期间设备已拔出");
                        was_connected = false;
                        root_initialized = false;
                        root_mps = None;
                        break;
                    }
                    // 【关键】重新插上手机后，hub 的下游端口状态还是旧的
                    // （上一次的使能/复位标志），必须显式复位那个端口，
                    // 否则新设备的事务在 hub 这一层就被挡住，
                    // 现象就是 SET_CONFIGURATION 反复失败、必须重启板子。
                    //
                    // 这里对整个 hub 的所有端口做一遍复位，不依赖「记住端口号」：
                    // 拔插后端口号可能变，盲扫一遍最省事（端口数很少，代价可忽略）。
                    println!("[usb] 复位 hub 下游端口后重试枚举");
                    let _ = enumerate::revive_all_hub_ports(&alloc).await;
                    // 不要再调 wait_for_device_event()：设备一直连着时驱动
                    // 不会重复发 Connected 事件，那个 await 会一直等下去。
                    Timer::after(Duration::from_millis(400)).await;
                }
            }
        }

        // 根 Hub 保持在线时，稍后继续扫描下游端口。
        Timer::after(Duration::from_millis(500)).await;
    }
}

/// 直接读 DWC2 的 HPRT 寄存器（0x4004_0440）。
/// bit0 = 当前连接，bit2 = 端口使能，bit17..18 = 速度。
fn usb_hprt() -> u32 {
    let base = esp_hal::peripherals::USB0::PTR as *const u32;
    unsafe { core::ptr::read_volatile(base.add(0x440 / 4)) }
}

fn usb_root_active() -> bool {
    const CONNECTED_AND_ENABLED: u32 = (1 << 0) | (1 << 2);
    usb_hprt() & CONNECTED_AND_ENABLED == CONNECTED_AND_ENABLED
}

/// 读 DWC2 的 GSNPSID（0x40），正常应返回 0x4f54_xxxx，用于判断寄存器是否可访问。
fn usb_gsnpsid() -> u32 {
    let base = esp_hal::peripherals::USB0::PTR as *const u32;
    unsafe { core::ptr::read_volatile(base.add(0x40 / 4)) }
}

/// 发送一个 ADB 包：24 字节头 + payload，遵循 AOSP 的两段式约定。
///
/// 两个必须自己处理的细节：
/// 1. embassy-usb-synopsys-otg 的 `write_fifo` 一次性把整个 buffer 灌进
///    DWC2 的小 TxFIFO，不检查空间；几百字节的 SIGNATURE / RSAPUBLICKEY
///    会溢出丢数据，所以 payload 必须按 MPS 分块。
/// 2. payload 长度恰好是 MPS 整数倍时总线上没有短包，FunctionFS 不会结束
///    request，adbd 会一直等 —— 必须补一个 ZLP（SIGNATURE 正好 256 字节）。
macro_rules! send_adb_packet {
    ($out:expr, $pkt:expr, $mps:expr) => {{
        let pkt: &[u8] = &$pkt;
        let mps: usize = $mps;
        let cut = core::cmp::min(adb_wire::HEADER_LEN, pkt.len());
        let (hdr, data) = pkt.split_at(cut);
        let cmd = if hdr.len() >= 4 {
            u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]])
        } else {
            0
        };
        println!(
            "[adb] -> {} data={} 字节（分 {} 包）",
            adb_wire::command_name(cmd),
            data.len(),
            (data.len() + mps - 1) / mps
        );
        // Go libadb 的写法：usb 必须分开发送 —— 先 24 字节头，再 payload。
        if let Err(e) = $out.request_out(hdr, true).await {
            println!("[adb] OUT(hdr) err={:?}", e);
            return Err("USB OUT 报文头发送失败");
        }
        // payload 必须**按 MPS 分块**发送。
        //
        // 驱动的 `write_fifo` 是把整个 buffer 一次性灌进 DWC2 TxFIFO，且完全
        // 不检查 FIFO 剩余空间。FIFO 装满后多出来的字节会被静默丢弃。
        // 723 字节的公钥远超 FIFO 深度，整包发必然残缺 —— adbd 拿到半截
        // 公钥后既不解析也不弹窗，手机一声不响（本次最隐蔽的一个坑）。
        // 每次只发一个 MPS（64B），FIFO 一定装得下。
        let mut off = 0usize;
        while off < data.len() {
            let end = core::cmp::min(off + mps, data.len());
            if let Err(e) = $out.request_out(&data[off..end], true).await {
                println!("[adb] OUT(data {}/{} @{}) err={:?}", end, data.len(), off, e);
                return Err("USB OUT 负载发送失败");
            }
            off = end;
        }
        // payload 长度是 MPS 整数倍时，总线上没有短包，adbd 的 FunctionFS
        // 不会结束这次 request，必须补 ZLP（签名 256B = 4×64 正是这种情况）。
        if !data.is_empty() && data.len() % mps == 0 {
            if let Err(e) = $out.request_out(&[], true).await {
                println!("[adb] OUT(zlp) err={:?}", e);
                return Err("USB OUT ZLP 发送失败");
            }
        }
    }};
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, esp_radio::wifi::Interface<'static>>) {
    runner.run().await
}

/// 周期打印网络状态：确认 AP 拿到地址、链路是否 up。
#[embassy_executor::task]
async fn net_monitor_task(stack: Stack<'static>) {
    loop {
        Timer::after(Duration::from_secs(10)).await;
        let ip = match stack.config_v4() {
            Some(c) => alloc::format!("{}", c.address),
            None => alloc::string::String::from("(未配置)"),
        };
        println!("[net] link_up={} ip={}", stack.is_link_up(), ip);
    }
}

/// WiFi controller 必须一直被持有，drop 掉会让射频停掉、AP 静默消失。
///
/// 同时承担「运行时改热点密码」的职责：`wifi_cfg::APPLY_CH` 收到新密码就
/// 用 `set_config` 重启 AP。controller 只有这一个持有者，所以改配置只能在这里做。
#[embassy_executor::task]
async fn wifi_hold_task(mut controller: esp_radio::wifi::WifiController<'static>) {
    loop {
        // 同时等「新密码」和「一小时兜底」，后者只是为了不让循环空转失去意义
        let pass = match embassy_time::with_timeout(
            Duration::from_secs(3600),
            wifi_cfg::APPLY_CH.receive(),
        )
        .await
        {
            Ok(p) => p,
            Err(_) => continue,
        };

        let ap = AccessPointConfig::default()
            .with_ssid(alloc::string::String::from(wifi_cfg::SSID))
            .with_password(alloc::string::String::from(pass.as_str()))
            .with_channel(6)
            .with_auth_method(AuthenticationMethod::Wpa2Personal)
            .with_max_connections(4);
        let cfg = WifiConfig::AccessPoint(ap);

        println!("[wifi] 应用新密码，重启 AP…");
        match controller.set_config(&cfg) {
            Ok(()) => println!("[wifi] AP 已用新密码重启，客户端需重新连接"),
            Err(e) => println!("[wifi] 应用新密码失败：{:?}", e),
        }
    }
}

#[embassy_executor::task]
async fn dhcp_task(stack: Stack<'static>) {
    net::run(stack).await
}

/// 建 bulk 管道 -> 跑一次完整 ADB 会话 -> 打印 shell 结果
async fn run(
    alloc: &impl UsbHostAllocator<'static>,
    iface: enumerate::AdbInterface,
    hub_mps: Option<u16>,
    key: &adbkey::AdbKey,
) -> Result<(), &'static str> {
    let dev_addr = iface.dev_addr;
    let hub_port = iface.hub_port;

    let (addr_in, mps_in) = iface.ep_in.ok_or("缺少 bulk IN 端点")?;
    let (addr_out, mps_out) = iface.ep_out.ok_or("缺少 bulk OUT 端点")?;

    let ep_in_info = EndpointInfo {
        addr: EndpointAddress::from_parts((addr_in & 0x7F) as usize, Direction::In),
        ep_type: EndpointType::Bulk,
        max_packet_size: mps_in,
        interval_ms: 0,
    };
    let ep_out_info = EndpointInfo {
        addr: EndpointAddress::from_parts((addr_out & 0x7F) as usize, Direction::Out),
        ep_type: EndpointType::Bulk,
        max_packet_size: mps_out,
        interval_ms: 0,
    };

    let mut in_pipe = alloc
        .alloc_pipe::<pipe::Bulk, pipe::In>(dev_addr, &ep_in_info, None)
        .map_err(|_| "分配 bulk IN 管道失败")?;
    let mut out_pipe = alloc
        .alloc_pipe::<pipe::Bulk, pipe::Out>(dev_addr, &ep_out_info, None)
        .map_err(|_| "分配 bulk OUT 管道失败")?;
    println!(
        "[adb] bulk 管道就绪 IN={:#04x} OUT={:#04x}",
        addr_in, addr_out
    );

    // 初始命令用 BOOT_COMMAND（仅用于握手后自检），之后每条命令都从队列取。
    let mut session =
        adb_wire::session::AdbHost::new(key, include_bytes!("../keys/adbkey.pub"), BOOT_COMMAND);
    // 自检：确认内嵌公钥完整（总长与首字节），排查编译期内容异常。
    {
        let pk: &[u8] = include_bytes!("../keys/adbkey.pub");
        println!("[key] pubkey {} 字节", pk.len());
    }
    let mut tx: Vec<Vec<u8>> = vec![session.start()];
    println!("[adb] CNXN 已发；首次连接请在手机上点「允许 USB 调试」");

    // 必须给足多包空间：驱动用 `read 字节数 / MPS` 推算 DPID 翻转次数，
    // buffer 缩到单个 MPS 会让翻转判断错位、bulk IN 报 BadResponse。
    // 一次最多收 4 个包，跨包 ADB 报文重组由 session 层负责。
    let mut usb_buf = vec![0u8; core::cmp::max(mps_in as usize * 4, 256)];
    // 手机要生成 RSA token、弹「允许 USB 调试」授权框，期间 bulk IN 会连续 NAK。
    // 单次 IN 超时不是致命错误，必须持续重试，否则握手会在授权前就退出。
    let mut in_retry: u32 = 0;
    // 当前正在执行的命令名，仅用于日志
    let mut cur_cmd = alloc::string::String::from(BOOT_COMMAND);
    // 当前命令的唯一 id（0 = 自检的 BOOT_COMMAND，不属于任何 Web 请求）
    let mut cur_id: u32 = 0;
    // 已走过的循环轮数。用来给「认证一直不通过」设上限，
    // 否则手机不在时会无限空转，拔插永远感知不到。
    let mut auth_rounds: u32 = 0;
    // 下游端口「疑似断开」连续次数。hub 端口复位、C_PORT_CONNECTION 变更位
    // 或手机端 USB 角色重协商，都会让单次端口状态读到 conn=0 / control_in 失败；
    // 单次就结束会话会让刚认证成功的连接立刻掉线，然后陷入重枚举循环。
    // 连续 3 次（约 1.5s）确认才当作真拔出。
    let mut disconnect_streak: u32 = 0;

    loop {
        // 【每轮循环开头查设备】
        //
        // `conn=0` → 设备真拔了。但注意：**插着 hub 时拔手机，conn 不会变 0**
        // （hub 本身还连着，根端口一直是 connected），所以这条只能兜住
        // 「整个 hub 被拔掉」的情况。只拔手机的情况靠循环末尾的
        // auth_rounds 计数（连续无数据）来检测。
        if !usb_root_active() {
            return Err("设备已拔出（主循环检测）");
        }

        // AOSP UsbConnection::Write 分两段：先 24 字节 amessage，再 payload。
        // 合并成一个 URB 会让 adbd 卡在等 payload。
        //
        // 注意：必须先记下「这一轮有没有发包」，再去 drain。
        // 以前写成 `for .. in tx.drain(..)` 之后再判断 `!tx.is_empty()`，
        // 那时 tx 已经被清空，条件恒为 false，导致「发完 CNXN 等 100ms」
        // 这段延时从来没生效过 —— 手机刚 SET_CONFIGURATION 完立刻发 IN，
        // 撞上端口切换窗口，第一次 IN 就 BadResponse。
        let sent_this_round = !tx.is_empty();
        for pkt in tx.drain(..) {
            // 公钥包（A_AUTH + arg0=3 + 723 字节）单独标记，便于在日志里确认
            if pkt.len() > adb_wire::HEADER_LEN + 500 {
                let arg0 = u32::from_le_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
                if arg0 == adb_wire::AUTH_RSAPUBLICKEY {
                    println!(
                        "[pubkey] 发送公钥包：总长 {} 字节（含 24 头），payload {} 字节",
                        pkt.len(),
                        pkt.len() - adb_wire::HEADER_LEN
                    );
                }
            }
            send_adb_packet!(out_pipe, pkt, mps_out as usize);
        }

        // 发完 CNXN 后给 adbd 一点时间准备 token，并让 USB 总线安静下来
        // （刚做完 SET_CONFIGURATION + SET_ADDRESS，立刻发 IN 容易撞上端口
        // 切换窗口，表现就是第一次 IN 就 BadResponse、端口随即被 hub 失能）。
        if in_retry == 0 && sent_this_round {
            Timer::after(Duration::from_millis(100)).await;
        }

        // 手机不回包时 request_in 会一直堵着（驱动对 NAK 无限重试），
        // 所以必须加超时；但超时取消会破坏通道状态，一旦超时就重建 IN 管道。
        let mut need_rebuild_in = false;
        let n = match embassy_time::with_timeout(
            Duration::from_millis(if session.awaiting_second_token() {
                1200
            } else {
                3000
            }),
            in_pipe.request_in(&mut usb_buf),
        )
        .await
        {
            Err(_) => {
                // 超时了先看设备还在不在 —— 这是「拔了再插没反应」的关键修复点。
                // 手机被拔掉后 request_in 会一直超时，如果只在这里傻等重试，
                // 主循环要 30 次（约 90 秒）才知道设备没了，而且期间反复重建
                // IN 管道会留下脏状态，等再插回来也接不上。
                if usb_hprt() & 1 == 0 {
                    return Err("设备已拔出（IN 超时 + conn=0）");
                }
                // AOSP：私钥用尽后发公钥。部分 ROM 验签失败后不主动发新 token，
                // 只能超时后自己补发，adbd 收到公钥才会弹授权框。
                if let Some(pk) = session.pending_publickey() {
                    println!("[adb] 未等到新 token，补发公钥（应触发手机弹窗）");
                    tx.push(pk);
                    Timer::after(Duration::from_millis(50)).await;
                    for p in tx.drain(..) {
                        send_adb_packet!(out_pipe, p, mps_out as usize);
                    }
                }
                need_rebuild_in = true;
                in_retry += 1;
                // 30 次太久，授权阶段设备一直 NAK 是正常的，但 15 次足够判断
                if in_retry > 15 {
                    return Err("长时间无响应，重新枚举");
                }
                Timer::after(Duration::from_millis(30)).await;
                0
            }
            Ok(Ok(n)) => {
                in_retry = 0;
                if n >= 4 {
                    let cmd = u32::from_le_bytes([usb_buf[0], usb_buf[1], usb_buf[2], usb_buf[3]]);
                    println!(
                        "[adb] <- {} {} 字节 first={:02x?}",
                        adb_wire::command_name(cmd),
                        n,
                        &usb_buf[..core::cmp::min(n, 8)]
                    );
                } else {
                    println!("[adb] <- 短包 {} 字节", n);
                }
                n
            }
            Ok(Err(e)) => {
                in_retry += 1;
                if in_retry <= 3 || in_retry % 10 == 0 {
                    println!("[adb] bulk IN err={:?}（{}）", e, in_retry);
                }
                // bulk IN 报错最常见的原因就是设备被拔掉（通道被硬件中止）。
                // 立刻确认 conn，掉了就干净退出，让外层重新走一遍端口复位 +
                // 枚举流程，不要在这里反复重建管道留下脏状态。
                if usb_hprt() & 1 == 0 {
                    return Err("设备已拔出（IN 报错 + conn=0）");
                }
                need_rebuild_in = true;
                if in_retry > 15 {
                    return Err("USB IN 持续失败，设备可能已断开");
                }
                Timer::after(Duration::from_millis(20)).await;
                0
            }
        };
        if need_rebuild_in {
            // 丢弃被打断的通道，重建一条干净的，DPID 从头开始
            drop(in_pipe);
            in_pipe = alloc
                .alloc_pipe::<pipe::Bulk, pipe::In>(dev_addr, &ep_in_info, None)
                .map_err(|_| "重建 bulk IN 管道失败")?;
            if n == 0 {
                continue;
            }
        }

        if n == 0 {
            Timer::after(Duration::from_millis(10)).await;
            continue;
        }

        let (responses, finished) = session.feed(&usb_buf[..n])?;
        if !responses.is_empty() {
            println!(
                "[adb] 响应{}个 sig_sent={} pub_sent={} phase={:?}",
                responses.len(),
                session.signature_sent(),
                session.publickey_sent(),
                session.phase()
            );
        } else {
            println!("[adb] <- 已收 {} 字节，报文未完整，继续读", n);
        }
        tx.extend(responses);

        // 第一次认证通过（手机会回 CNXN），把 READY 打开让 Web 端可发命令。
        if !bridge::is_ready() && session.is_authenticated() {
            bridge::set_ready(true);
            println!("[adb] 认证完成，Web 控制台可用");
        }

        if let Some(output) = finished {
            let text = core::str::from_utf8(&output).unwrap_or("<非 UTF-8 输出>");
            let shown = if text.is_empty() { "(无输出)" } else { text };
            println!("[adb] {} -> {}", cur_cmd, shown.trim());

            // 把最后一批响应（OKAY / CLSE）发出去
            for pkt in tx.drain(..) {
                send_adb_packet!(out_pipe, pkt, mps_out as usize);
            }

            // 结果写进结果槽，带上命令 id，Web 端按 id 精确取。
            // 内部任务（热点监控）的结果走独立槽，Web 取不到，互不干扰。
            if cur_id != 0 {
                bridge::publish(cur_id, shown);
            }

            // 空闲时每 500ms 检查一次物理连接，保持健康的会话可用。
            let job = loop {
                match embassy_time::with_timeout(Duration::from_millis(500), bridge::next_job())
                    .await
                {
                    Ok(c) => break c,
                    Err(_) => {
                        // 设备被拔掉 -> 立刻结束会话，让外层重新枚举
                        if !usb_root_active() {
                            return Err("等命令期间设备被拔出");
                        }
                        // 根端口若是 Hub，手机拔掉时 HPRT.conn 仍为 1；直接查询
                        // 下游端口，连续多次确认断开才结束旧会话并进入重枚举。
                        if hub_port != 0 {
                            let present = enumerate::hub_port_connected(
                                alloc,
                                hub_mps.ok_or("缺少 Hub 控制端点信息")?,
                                hub_port,
                            )
                            .await
                            .unwrap_or(false);
                            if present {
                                disconnect_streak = 0;
                            } else {
                                disconnect_streak += 1;
                                if disconnect_streak >= 3 {
                                    println!(
                                        "[usb] 下游端口连续 {} 次无连接，判定手机已拔出",
                                        disconnect_streak
                                    );
                                    return Err("Hub 下游手机已拔出");
                                }
                            }
                        }
                    }
                }
            };

            cur_cmd.clear();
            let _ = cur_cmd.push_str(job.cmd.as_str());
            cur_id = job.id;
            // 内部任务（热点监控）的 id 要写进独立槽，这样本轮结束时
            // `bridge::publish` 能按 id 分辨该写哪个槽，不会污染 Web 的结果。
            if job.internal {
                bridge::mark_running_internal(cur_id);
            } else {
                bridge::mark_running(cur_id);
            }
            println!("[adb] 执行下一条命令（id={}）：{}", cur_id, cur_cmd);
            session.set_service(cur_cmd.as_str());
            match session.open_service() {
                Some(open) => {
                    let arg0 = u32::from_le_bytes([open[4], open[5], open[6], open[7]]);
                    println!(
                        "[adb] -> OPEN local_id={} payload={} 字节",
                        arg0,
                        open.len() - 24
                    );
                    send_adb_packet!(out_pipe, open, mps_out as usize);
                }
                None => {
                    println!("[adb] open_service 返回 None（未认证？phase 异常），结束会话");
                    return Err("无法发起新命令");
                }
            }
        }

        // 统计「连续没收到任何数据」的轮数。
        // 手机被拔掉后 bulk IN 会持续报错/超时（n 一直是 0），
        // 这时 AUTH 循环不会自己退出，必须靠这个计数兜底。
        // 收到真实数据就清零，正常会话不会被误杀。
        if n == 0 {
            auth_rounds = auth_rounds.saturating_add(1);
            // 约 6 秒（每轮含超时+重建管道，粗算 200 轮）
            if auth_rounds > 200 {
                return Err("连续无数据，设备可能已拔出，重新枚举");
            }
        } else {
            auth_rounds = 0;
        }
    }
}
