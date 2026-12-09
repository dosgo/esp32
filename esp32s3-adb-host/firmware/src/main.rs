//! ESP32-S3 自己当 ADB host：直连安卓手机，完成 CNXN + RSA 认证，
//! 执行一条 `shell:` 命令并把结果打印到 UART0。
//!
//! 与 `esp32s3-adb-proxy` 的区别：那个项目只做 USB bulk <-> TCP 转发，
//! ADB 协议由 PC 上的 adb 客户端跑；本固件在板子上跑完整 ADB host 协议，
//! 不需要 PC、不需要 WiFi、不需要 TCP。
//!
//! 硬件 / 接线：
//!   - 板载「USB / OTG」Type-C 口的 D+/D- 就是 GPIO20/19，直接可用
//!   - 因 CC 下拉的角色问题，中间需要一个 USB-A 母座（OTG 转接头），
//!     或直接用带外部供电的 USB Hub；Hub 下游由固件自动遍历
//!   - 手机侧 VBUS 必须有外部 5V（hub 供电口即可），且与开发板共地
//!   - 开发板用「UART / COM」那个口插 PC 供电 + 烧录 + 看日志
//!   - host 模式占用 GPIO19/20，USB-Serial-JTAG 会消失（COM5 之类），
//!     所以日志固定走 UART0 -> CH343 -> COM6
//!
//! 首次连接：手机会弹「允许 USB 调试吗」，勾选「一律允许」并确定。
//! 之后 adbd 记住这把专用 key，重启也不用再点。

#![no_std]
#![no_main]

extern crate alloc;

mod adbkey;
mod enumerate;
mod usb_host;

use alloc::{vec, vec::Vec};
use embassy_time::{Duration, Timer};
use embassy_usb_driver::{
    Direction, EndpointAddress, EndpointInfo, EndpointType,
    host::{DeviceEvent, UsbHostAllocator, UsbHostController, UsbPipe, pipe},
};
use embassy_usb_synopsys_otg::host::OtgHost;
use esp_backtrace as _;
use esp_bootloader_esp_idf::esp_app_desc;
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::interrupt::software::SoftwareInterruptControl;
use esp_hal::timer::timg::TimerGroup;
use esp_println::println;

esp_app_desc!();

// ---------------------------------------------------------------------------
// 要改的只有这两项
// ---------------------------------------------------------------------------
/// 连接成功后对手机执行的 shell 命令
const SHELL_COMMAND: &str = "getprop ro.product.model";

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
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    // RSA-2048 签名需要堆；S3 内部 RAM 512KB，200KB 足够
    esp_alloc::heap_allocator!(size: 200 * 1024);

    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let sw_int = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, sw_int.software_interrupt0);

    // esp-hal 的 Usb guard：打开 USB0 外设时钟并解除复位。
    // 必须在 usb_host::init() 之前创建，且保持存活到程序结束（main -> ! 不会 drop），
    // 否则 DWC2 寄存器不可访问，host 驱动会永远等不到设备连接事件。
    let _usb_clock_guard = esp_hal::otg_fs::Usb::new(
        peripherals.USB0,
        peripherals.GPIO20,
        peripherals.GPIO19,
    );

    println!("=== ESP32-S3 ADB host (UART0 / COM6) ===");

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

    let instance = if VBUS_SWITCHED {
        let mut vbus = Output::new(peripherals.GPIO4, Level::Low, OutputConfig::default());
        usb_host::init(Some(&mut vbus))
    } else {
        usb_host::init(None)
    };
    let mut host = OtgHost::new(instance);
    let alloc = host.allocator();
    println!("[usb] OTG host 已启动，等待手机插入");

    loop {
        match host.wait_for_device_event().await {
            DeviceEvent::Connected(speed) => {
                println!("[usb] 设备插入，速率 {:?}", speed);
                let mut attempts = 0u32;
                loop {
                    match enumerate::enumerate_adb(&alloc).await {
                        Ok(iface) => {
                            let port = iface.hub_port;
                            match run(&alloc, iface, &key).await {
                                Ok(()) => break,
                                Err(e) => println!("[adb] 会话结束：{}", e),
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
                            let _ = enumerate::revive_hub_port(
                                &alloc,
                                enumerate::DEV_ADDR,
                                1,
                            )
                            .await;
                            Timer::after(Duration::from_millis(600)).await;
                        }
                    }
                }
            }
            DeviceEvent::Disconnected => println!("[usb] 设备拔出"),
            DeviceEvent::Overcurrent => println!("[usb] VBUS 过流，检查 5V 供电"),
            _ => {}
        }
        Timer::after(Duration::from_millis(500)).await;
    }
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

/// 建 bulk 管道 -> 跑一次完整 ADB 会话 -> 打印 shell 结果
async fn run(
    alloc: &impl UsbHostAllocator<'static>,
    iface: enumerate::AdbInterface,
    key: &adbkey::AdbKey,
) -> Result<(), &'static str> {
    let dev_addr = iface.dev_addr;
    // hub 端口号仅用于枚举阶段，run() 内部不直接使用（端口失效由外层重枚举处理）。
    let _hub_port = iface.hub_port;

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

    let mut session = adb_wire::session::AdbHost::new(
        key,
        include_bytes!("../keys/adbkey.pub"),
        SHELL_COMMAND,
    );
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

    loop {
        // AOSP UsbConnection::Write 分两段：先 24 字节 amessage，再 payload。
        // 合并成一个 URB 会让 adbd 卡在等 payload。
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
        if in_retry == 0 && !tx.is_empty() {
            Timer::after(Duration::from_millis(100)).await;
        }

        // 手机不回包时 request_in 会一直堵着（驱动对 NAK 无限重试），
        // 所以必须加超时；但超时取消会破坏通道状态，一旦超时就重建 IN 管道。
        let mut need_rebuild_in = false;
        let n = match embassy_time::with_timeout(
            Duration::from_millis(if session.awaiting_second_token() { 1200 } else { 3000 }),
            in_pipe.request_in(&mut usb_buf),
        )
        .await
        {
            Err(_) => {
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
                if in_retry > 30 {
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
                need_rebuild_in = true;
                if in_retry > 30 {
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
            println!("[adb] 收到手机报文，生成 {} 个响应包", responses.len());
        } else {
            println!("[adb] <- 已收 {} 字节，报文未完整，继续读", n);
        }
        tx.extend(responses);

        if let Some(output) = finished {
            let text = core::str::from_utf8(&output).unwrap_or("<非 UTF-8 输出>");
            println!("[adb] shell `{}` -> {}", SHELL_COMMAND, text.trim());
            // 把最后一批响应（OKAY / CLSE）发出去再收工
            for pkt in tx.drain(..) {
                send_adb_packet!(out_pipe, pkt, mps_out as usize);
            }
            return Ok(());
        }
    }
}
