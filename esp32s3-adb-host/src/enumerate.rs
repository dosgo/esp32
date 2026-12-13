//! 最小 USB 枚举 + 描述符解析：定位安卓手机的 ADB 接口
//!
//! 支持两种拓扑：
//!   1. 手机直连根端口（或纯 OTG 转接线）
//!   2. 手机挂在 USB Hub 下游（带供电的 OTG Hub / 多口 HUB）
//!      —— 需要先激活 hub、给下游端口上电并复位，再枚举下游设备。
//!
//! ADB 接口特征：bInterfaceClass=0xFF, bInterfaceSubClass=0x42,
//! bInterfaceProtocol=0x01，下挂一对 bulk IN/OUT 端点。

use alloc::vec::Vec;
use crate::adb_wire;
use embassy_time::{Duration, Timer};
use embassy_usb_driver::{
    host::{pipe, UsbHostAllocator, UsbPipe},
    Direction, EndpointAddress, EndpointInfo, EndpointType,
};
use embassy_usb_synopsys_otg::host::{Channel, OtgHostAllocator};
use esp_println::println;

/// 根端口设备地址（直连手机，或 Hub 本身）
pub const DEV_ADDR: u8 = 1;
/// Hub 下游手机地址
const HUB_DOWN_ADDR: u8 = 2;

const DESC_DEVICE: u8 = 0x01;
const DESC_CONFIG: u8 = 0x02;
const DESC_HUB: u8 = 0x29;

const HUB_CLASS: u8 = 0x09;
const REQ_GET_STATUS: u8 = 0x00;
const REQ_CLEAR_FEATURE: u8 = 0x01;
const REQ_SET_FEATURE: u8 = 0x03;
const FEAT_PORT_POWER: u8 = 8;
const FEAT_PORT_RESET: u8 = 4;
const FEAT_C_PORT_RESET: u8 = 20;
const FEAT_C_PORT_CONNECTION: u8 = 16;

const ST_CONNECTION: u32 = 1 << 0;
const ST_ENABLE: u32 = 1 << 1;
const ST_RESET: u32 = 1 << 4;
/// 连接变更位（现在只用于注释/排障，判在不在不再看它）
#[allow(dead_code)]
const ST_C_CONNECTION: u32 = 1 << 16;
/// 复位完成变更位（仅在注释中引用，留作参考）
#[allow(dead_code)]
const ST_C_RESET: u32 = 1 << 20;

#[derive(Clone, Copy, Debug, Default)]
pub struct AdbInterface {
    /// 该接口所在设备的 USB 地址（直连=1，Hub 下游=2）
    pub dev_addr: u8,
    /// 若挂在 hub 下游，手机所在端口号（直连为 0）
    pub hub_port: u16,
    pub config_value: u8,
    pub interface_number: u8,
    /// (端点地址含 0x80 方向位, 最大包长)
    pub ep_in: Option<(u8, u16)>,
    pub ep_out: Option<(u8, u16)>,
}

impl AdbInterface {
    pub fn is_complete(&self) -> bool {
        self.ep_in.is_some() && self.ep_out.is_some()
    }
}

fn get_descriptor(desc_type: u8, desc_index: u8, len: u16) -> [u8; 8] {
    [
        0x80,
        0x06,
        desc_index,
        desc_type,
        0x00,
        0x00,
        (len & 0xFF) as u8,
        (len >> 8) as u8,
    ]
}

fn set_address(addr: u8) -> [u8; 8] {
    [0x00, 0x05, addr, 0x00, 0x00, 0x00, 0x00, 0x00]
}

fn set_configuration(value: u8) -> [u8; 8] {
    [0x00, 0x09, value, 0x00, 0x00, 0x00, 0x00, 0x00]
}

fn get_hub_descriptor() -> [u8; 8] {
    // 0xA0 = IN | CLASS | DEVICE
    [0xA0, 0x06, 0x00, DESC_HUB, 0x00, 0x00, 0x08, 0x00]
}

fn get_port_status(port: u16) -> [u8; 8] {
    // 0xA3 = IN | CLASS | OTHER, wIndex = port, wLength = 4
    [
        0xA3,
        REQ_GET_STATUS,
        0x00,
        0x00,
        port as u8,
        (port >> 8) as u8,
        0x04,
        0x00,
    ]
}

fn port_feature(req: u8, feature: u8, port: u16) -> [u8; 8] {
    // 0x23 = OUT | CLASS | OTHER, wValue = feature, wIndex = port
    [
        0x23,
        req,
        feature,
        0x00,
        port as u8,
        (port >> 8) as u8,
        0x00,
        0x00,
    ]
}

type CtrlPipe<'a> = Channel<'a, pipe::Control, pipe::InOut>;

fn ep0_info(mps: u16) -> EndpointInfo {
    EndpointInfo {
        addr: EndpointAddress::from_parts(0, Direction::Out),
        ep_type: EndpointType::Control,
        max_packet_size: mps,
        interval_ms: 0,
    }
}

/// 默认地址 0 探路 -> SET_ADDRESS(addr)，返回该设备 ep0 的 MPS
async fn assign_address(alloc: &OtgHostAllocator<'_>, addr: u8) -> Result<u16, &'static str> {
    let mut p0: CtrlPipe<'_> = alloc
        .alloc_pipe::<pipe::Control, pipe::InOut>(0, &ep0_info(8), None)
        .map_err(|_| "分配默认控制管道失败")?;
    let mut hdr = [0u8; 8];
    p0.control_in(&get_descriptor(DESC_DEVICE, 0, 8), &mut hdr)
        .await
        .map_err(|_| "读取 device 描述符(8) 失败")?;
    let mps = core::cmp::max(hdr[7] as u16, 8);
    println!("[usb] ep0 MPS = {}", mps);
    p0.control_out(&set_address(addr), &[])
        .await
        .map_err(|_| "SET_ADDRESS 失败")?;
    drop(p0);
    Timer::after(Duration::from_millis(10)).await;
    Ok(mps)
}

/// 读取并解析一个已分配地址的设备：打印 VID/PID 与全部接口，
/// 返回 (是否为 Hub, ADB 接口草稿)。
async fn read_and_parse(pipe: &mut CtrlPipe<'_>) -> Result<(bool, AdbInterface), &'static str> {
    let mut dev = [0u8; 18];
    pipe.control_in(&get_descriptor(DESC_DEVICE, 0, 18), &mut dev)
        .await
        .map_err(|_| "读取 device 描述符(18) 失败")?;
    let vid = u16::from_le_bytes([dev[8], dev[9]]);
    let pid = u16::from_le_bytes([dev[10], dev[11]]);
    println!("[usb] 设备 VID={:#06x} PID={:#06x}", vid, pid);

    let mut cfg_hdr = [0u8; 4];
    pipe.control_in(&get_descriptor(DESC_CONFIG, 0, 4), &mut cfg_hdr)
        .await
        .map_err(|_| "读取 config 描述符头失败")?;
    let total = u16::from_le_bytes([cfg_hdr[2], cfg_hdr[3]]);
    println!("[usb] 配置描述符总长 = {} 字节", total);

    let take = core::cmp::min(total as usize, 512);
    let mut cfg: Vec<u8> = Vec::with_capacity(take);
    cfg.resize(take, 0);
    let n = pipe
        .control_in(&get_descriptor(DESC_CONFIG, 0, take as u16), &mut cfg)
        .await
        .map_err(|_| "读取 config 描述符失败")?;
    cfg.truncate(n);
    if n < 9 {
        return Err("配置描述符过短");
    }

    let mut found = AdbInterface::default();
    found.config_value = cfg[5];

    let mut is_hub = false;
    let mut in_adb_iface = false;
    let mut i = 0usize;
    while i + 1 < n {
        let len = cfg[i] as usize;
        let typ = cfg[i + 1];
        if len < 2 || i + len > n {
            break;
        }
        match typ {
            0x04 => {
                let class = cfg[i + 5];
                let sub = cfg[i + 6];
                let proto = cfg[i + 7];
                if class == HUB_CLASS {
                    is_hub = true;
                }
                in_adb_iface = class == adb_wire::ADB_CLASS
                    && sub == adb_wire::ADB_SUBCLASS
                    && proto == adb_wire::ADB_PROTOCOL;
                if in_adb_iface {
                    found.interface_number = cfg[i + 2];
                    println!("[usb] 找到 ADB 接口 #{}", cfg[i + 2]);
                } else {
                    println!(
                        "[usb] 接口 #{} class={:#04x} sub={:#04x} proto={:#04x} (非 ADB)",
                        cfg[i + 2],
                        class,
                        sub,
                        proto
                    );
                }
            }
            0x05 if in_adb_iface => {
                let addr = cfg[i + 2];
                let mps = u16::from_le_bytes([cfg[i + 4], cfg[i + 5]]);
                if addr & 0x80 != 0 {
                    found.ep_in = Some((addr, mps));
                    println!("[usb]   ADB bulk IN  EP={:#04x} MPS={}", addr, mps);
                } else {
                    found.ep_out = Some((addr, mps));
                    println!("[usb]   ADB bulk OUT EP={:#04x} MPS={}", addr, mps);
                }
            }
            _ => {}
        }
        i += len;
    }

    Ok((is_hub, found))
}

/// 枚举并激活 ADB 接口。`OtgHostAllocator` 是 Copy 的，按值传即可。
pub async fn enumerate_adb(
    alloc: &OtgHostAllocator<'_>,
    root_mps: &mut Option<u16>,
) -> Result<AdbInterface, &'static str> {
    Timer::after(Duration::from_millis(200)).await;

    // ---------- 阶段 1：根端口设备 ----------
    // Hub 保持连接时，重扫下游仍应使用 Hub 已分配的地址。
    let mps0 = match *root_mps {
        Some(mps) => mps,
        None => {
            let mps = assign_address(alloc, DEV_ADDR).await?;
            *root_mps = Some(mps);
            mps
        }
    };
    let mut pipe: CtrlPipe<'_> = alloc
        .alloc_pipe::<pipe::Control, pipe::InOut>(DEV_ADDR, &ep0_info(mps0), None)
        .map_err(|_| "重新分配控制管道失败")?;
    let (is_hub, mut found) = read_and_parse(&mut pipe).await?;

    if !is_hub {
        if !found.is_complete() {
            return Err("未找到完整 ADB 接口（手机需开启 USB 调试）");
        }
        pipe.control_out(&set_configuration(found.config_value), &[])
            .await
            .map_err(|_| "SET_CONFIGURATION 失败")?;
        drop(pipe);
        Timer::after(Duration::from_millis(50)).await;
        found.dev_addr = DEV_ADDR;
        println!("[usb] 已激活配置 {}，ADB 接口就绪", found.config_value);
        return Ok(found);
    }

    // ---------- 阶段 2：USB Hub，激活并复位下游端口 ----------
    println!("[usb] 这是 USB Hub，开始遍历下游端口");
    pipe.control_out(&set_configuration(found.config_value), &[])
        .await
        .map_err(|_| "激活 Hub 配置失败")?;

    let mut hd = [0u8; 8];
    pipe.control_in(&get_hub_descriptor(), &mut hd)
        .await
        .map_err(|_| "读取 Hub 描述符失败")?;
    let ports = hd[2] as usize;
    println!("[usb] Hub 端口数 = {}", ports);
    if ports == 0 || ports > 8 {
        return Err("Hub 端口数异常");
    }

    for p in 1..=ports as u16 {
        // 某些 hub 是 gang/no power switching，SET_FEATURE 会 STALL，忽略即可
        let _ = pipe
            .control_out(&port_feature(REQ_SET_FEATURE, FEAT_PORT_POWER, p), &[])
            .await;
    }
    Timer::after(Duration::from_millis(150)).await;

    let mut target: Option<u16> = None;
    for p in 1..=ports as u16 {
        let mut st = [0u8; 4];
        if pipe.control_in(&get_port_status(p), &mut st).await.is_ok() {
            let s = u32::from_le_bytes(st);
            println!("[usb] Hub port {} status={:#010x}", p, s);
            if s & ST_CONNECTION != 0 && target.is_none() {
                target = Some(p);
            }
        }
    }
    let port = target.ok_or("Hub 下游未检测到设备（手机是否插在充电专用口）")?;

    // 先清掉这个端口上残留的变更位，再复位。
    // 带着挂起的 C_PORT_CONNECTION 去复位，复位后连接状态会短暂闪现再消失，
    // 导致后续枚举时端口被误判为无设备（实测 status 0x00010103 -> 0x00000103）。
    for feat in [FEAT_C_PORT_CONNECTION, FEAT_C_PORT_RESET] {
        let _ = pipe
            .control_out(&port_feature(REQ_CLEAR_FEATURE, feat, port), &[])
            .await;
    }
    Timer::after(Duration::from_millis(20)).await;

    // 清位后重新确认设备仍在该端口（避免选到刚掉线的端口）
    let mut recheck = [0u8; 4];
    if pipe
        .control_in(&get_port_status(port), &mut recheck)
        .await
        .is_ok()
    {
        let s = u32::from_le_bytes(recheck);
        println!(
            "[usb] 清位后 port {} status={:#010x} conn={}",
            port,
            s,
            s & 1
        );
        if s & ST_CONNECTION == 0 {
            return Err("清位后端口已无设备，请重新插拔手机");
        }
    }

    pipe.control_out(&port_feature(REQ_SET_FEATURE, FEAT_PORT_RESET, port), &[])
        .await
        .map_err(|_| "Hub 端口复位请求失败")?;

    // 复位后必须等到 PORT_ENABLE(bit1)=1 且 RESET(bit4)=0 才真正可用。
    // C_PORT_RESET(bit20) 只是「复位完成」的变更标志，单看它会把
    // 未使能的端口误判成 ready —— 实测该端口 status=0x00010101 时 ena=0，
    // 之后的 bulk IN 全部 FRMOR（设备不回 IN 令牌）。
    let mut ready = false;
    let mut last = 0u32;
    for _ in 0..60 {
        Timer::after(Duration::from_millis(20)).await;
        let mut st = [0u8; 4];
        if pipe
            .control_in(&get_port_status(port), &mut st)
            .await
            .is_ok()
        {
            let s = u32::from_le_bytes(st);
            last = s;
            if s & ST_ENABLE != 0 && s & ST_RESET == 0 {
                ready = true;
                break;
            }
        }
    }
    // 清两条变更位并各自回读确认，避免带着挂起的 C_PORT_* 去枚举下游。
    // USB 2.0 要求复位后下游设备有恢复时间；全速手机尤其需要。
    for (feat, name) in [
        (FEAT_C_PORT_RESET, "C_PORT_RESET"),
        (FEAT_C_PORT_CONNECTION, "C_PORT_CONNECTION"),
    ] {
        let _ = pipe
            .control_out(&port_feature(REQ_CLEAR_FEATURE, feat, port), &[])
            .await;
        let mut s = [0u8; 4];
        if pipe
            .control_in(&get_port_status(port), &mut s)
            .await
            .is_ok()
        {
            println!(
                "[usb] 清 {} 后 status={:#010x}",
                name,
                u32::from_le_bytes(s)
            );
        }
    }
    println!(
        "[usb] 复位后 port {} status={:#010x} ena={} reset={}",
        port,
        last,
        (last >> 1) & 1,
        (last >> 4) & 1
    );
    if !ready {
        return Err("Hub 端口复位后未使能（下游设备没完成握手）");
    }
    println!("[usb] Hub port {} 复位完成", port);
    drop(pipe);
    // 规范给的恢复时间是 10ms；留足 150ms，让 adbd 完成 usb 重新初始化。
    Timer::after(Duration::from_millis(150)).await;

    // ---------- 阶段 3：枚举 Hub 下游的手机 ----------
    // Full-Speed Hub 只是广播总线，默认地址 0 的事务会被转发到刚复位的端口。
    let mps1 = assign_address(alloc, HUB_DOWN_ADDR).await?;
    let mut pipe2: CtrlPipe<'_> = alloc
        .alloc_pipe::<pipe::Control, pipe::InOut>(HUB_DOWN_ADDR, &ep0_info(mps1), None)
        .map_err(|_| "分配下游设备控制管道失败")?;
    let (is_hub2, mut found2) = read_and_parse(&mut pipe2).await?;
    if is_hub2 || !found2.is_complete() {
        return Err("Hub 下游设备没有 ADB 接口（检查 USB 调试 / 是否数据口）");
    }
    // 端口刚使能，下游设备可能还在内部配置，SET_CONFIGURATION 重试几次
    let mut cfg_ok = false;
    for attempt in 0..5 {
        match pipe2
            .control_out(&set_configuration(found2.config_value), &[])
            .await
        {
            Ok(()) => {
                cfg_ok = true;
                break;
            }
            Err(e) => {
                println!("[usb] SET_CONFIGURATION 第 {} 次失败：{:?}", attempt + 1, e);
                Timer::after(Duration::from_millis(50)).await;
            }
        }
    }
    if !cfg_ok {
        return Err("SET_CONFIGURATION 失败");
    }
    drop(pipe2);
    Timer::after(Duration::from_millis(50)).await;

    found2.dev_addr = HUB_DOWN_ADDR;
    found2.hub_port = port;
    println!(
        "[usb] 已激活配置 {}，ADB 接口就绪 (addr {} / hub port {})",
        found2.config_value, found2.dev_addr, found2.hub_port
    );
    Ok(found2)
}

/// 复位 hub 上**所有**下游端口。
///
/// 拔插手机后我们不一定还知道它插在哪个口（端口号可能变），所以盲扫一遍。
/// 典型用途：枚举失败（SET_CONFIGURATION 失败）时，说明 hub 那一层还停在
/// 旧状态，必须把端口重新复位才能让新设备的事务通过。
pub async fn revive_all_hub_ports(alloc: &OtgHostAllocator<'_>) -> Result<(), &'static str> {
    // 先确认根端口上还是个 hub
    let mut pipe: CtrlPipe<'_> = alloc
        .alloc_pipe::<pipe::Control, pipe::InOut>(DEV_ADDR, &ep0_info(64), None)
        .map_err(|_| "分配 hub 控制管道失败")?;

    let mut hd = [0u8; 8];
    if pipe
        .control_in(&get_hub_descriptor(), &mut hd)
        .await
        .is_err()
    {
        return Err("读取 hub 描述符失败");
    }
    let ports = hd[2] as usize;
    if ports == 0 || ports > 8 {
        return Err("hub 端口数异常");
    }
    drop(pipe);

    for p in 1..=ports as u16 {
        // 逐个复位。失败不致命（有些端口本来就没插东西），继续下一个。
        let _ = revive_hub_port(alloc, DEV_ADDR, p).await;
    }
    Ok(())
}

/// 重新拉起 hub 下游端口：清 C_PORT_CONNECTION/C_PORT_RESET 残留状态位，
/// 再确认 PORT_ENABLE 仍为 1。DWC2 在 hub 路径下偶发 FRMOR（帧内无响应），
/// 多半是下游端口在枚举后被 hub 静默 suspend，重放一次 enable 即可恢复。
pub async fn revive_hub_port(
    alloc: &OtgHostAllocator<'_>,
    hub_addr: u8,
    port: u16,
) -> Result<(), &'static str> {
    let mut pipe: CtrlPipe<'_> = alloc
        .alloc_pipe::<pipe::Control, pipe::InOut>(hub_addr, &ep0_info(64), None)
        .map_err(|_| "重建 hub 控制管道失败")?;

    // 读一次端口状态，确认 enable 位还在
    let mut st = [0u8; 4];
    let status = if pipe
        .control_in(&get_port_status(port), &mut st)
        .await
        .is_ok()
    {
        u32::from_le_bytes(st)
    } else {
        0
    };
    println!(
        "[usb] hub port {} status={:#010x} ena={} conn={}",
        port,
        status,
        (status >> 1) & 1,
        status & 1
    );

    if status & ST_CONNECTION != 0 && status & ST_ENABLE == 0 {
        println!("[usb] 端口已失能，重新复位");
        let _ = pipe
            .control_out(&port_feature(REQ_SET_FEATURE, FEAT_PORT_RESET, port), &[])
            .await;
        for _ in 0..40 {
            Timer::after(Duration::from_millis(20)).await;
            let mut s = [0u8; 4];
            if pipe
                .control_in(&get_port_status(port), &mut s)
                .await
                .is_ok()
            {
                let v = u32::from_le_bytes(s);
                if v & ST_ENABLE != 0 {
                    break;
                }
            }
        }
        let _ = pipe
            .control_out(
                &port_feature(REQ_CLEAR_FEATURE, FEAT_C_PORT_RESET, port),
                &[],
            )
            .await;
        let _ = pipe
            .control_out(
                &port_feature(REQ_CLEAR_FEATURE, FEAT_C_PORT_CONNECTION, port),
                &[],
            )
            .await;
    }
    Ok(())
}

/// 查询 Hub 下游端口当前是否仍有设备。根端口上的 Hub 不会随手机拔出而断开，
/// 所以空闲等待命令时必须读端口状态，不能只看 DWC2 HPRT.conn。
///
/// **只按连接位判在不在**：端口状态字里的 ST_ENABLE / ST_RESET /
/// ST_C_CONNECTION 是「端口正在复位 / 有未清变更位」的瞬态，不代表手机被拔走。
/// 早期用 `(status & mask) == (CONNECTION | ENABLE)` 判，手机端 USB 角色
/// 短暂重协商或 hub 端口挂起一个变更位，就会被误判成拔出，run() 立刻结束
/// 会话并重枚举 —— 实测现象是「认证刚完成、跑了几条命令就掉线，
/// 之后一直刷 Hub 下游未检测到设备」。真正的拔出要用连续多次 conn=0 去抖。
pub async fn hub_port_connected(
    alloc: &impl UsbHostAllocator<'static>,
    hub_mps: u16,
    port: u16,
) -> Result<bool, &'static str> {
    let mut pipe = alloc
        .alloc_pipe::<pipe::Control, pipe::InOut>(DEV_ADDR, &ep0_info(hub_mps), None)
        .map_err(|_| "分配 hub 状态管道失败")?;
    let mut st = [0u8; 4];
    let n = pipe.control_in(&get_port_status(port), &mut st)
        .await
        .map_err(|_| "读取 hub 端口状态失败")?;
    Ok(n == st.len() && u32::from_le_bytes(st) & ST_CONNECTION != 0)
}
