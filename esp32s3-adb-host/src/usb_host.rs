//! ESP32-S3 USB OTG **Host 模式** 初始化（HAL 层）
//!
//! 复用自 `esp32s3-adb-proxy`，未改动。
//!
//! esp-hal 1.1.2 的 `otg_fs` 只实现了 device 模式，`Usb::_enable()` 里把 OTG
//! 角色信号硬编码成了 device（IDDIG=High / BVALID=High / VBUSVALID=High /
//! AVALID=Low）。要做 host 就得把这些反过来，其余 PHY/PAD 上电流程与
//! esp-hal 保持一致，然后把寄存器交给 embassy-usb-synopsys-otg 的 host 驱动。

use embassy_usb_synopsys_otg::{
    PhyType,
    host::{HostStateStorage, OtgHostInstance, on_host_interrupt},
    otg_v1::Otg,
};
use esp_hal::gpio::{InputSignal, Level};
use esp_hal::handler;
use esp_hal::interrupt::{self, Priority};
use esp_hal::peripherals::{LPWR, USB_WRAP};

/// DWC2 主机通道数：控制管道 + ADB bulk IN + bulk OUT = 3 条，留 1 条余量。
pub const CHANNEL_COUNT: usize = 4;

static HOST_STATE: HostStateStorage<CHANNEL_COUNT> = HostStateStorage::new();

#[inline(always)]
fn regs() -> Otg {
    unsafe { Otg::from_ptr(esp_hal::peripherals::USB0::PTR as *mut ()) }
}

/// 初始化 USB OTG 为 host 模式，返回可直接喂给 `OtgHost::new()` 的实例。
///
/// `vbus_pin`：可选的 VBUS 5V 开关 GPIO。ESP32-S3 没有片上 5V，手机侧 VBUS
/// 必须外部供电，否则手机不会枚举。
/// - 有可控开关 → 传 `Some(&mut pin)`
/// - VBUS 由外部电源常供（推荐，飞线到 USB-A 母座）→ 传 `None`
pub fn init(vbus_pin: Option<&mut esp_hal::gpio::Output<'static>>) -> OtgHostInstance<'static> {
    // ---------- 1. PHY / PAD 上电（与 esp-hal device 模式一致） ----------
    USB_WRAP::regs().otg_conf().modify(|_, w| {
        w.usb_pad_enable().set_bit();
        w.phy_sel().clear_bit(); // 0 = 内部 PHY
        w.clk_en().set_bit();
        w.ahb_clk_force_on().set_bit();
        w.phy_clk_force_on().set_bit()
    });

    LPWR::regs().usb_conf().modify(|_, w| {
        w.sw_hw_usb_phy_sel().set_bit();
        w.sw_usb_phy_sel().set_bit()
    });

    // ---------- 2. 角色信号翻转成 host（A-device） ----------
    InputSignal::USB_OTG_IDDIG.connect_to(&Level::Low);
    InputSignal::USB_SRP_BVALID.connect_to(&Level::Low);
    InputSignal::USB_OTG_VBUSVALID.connect_to(&Level::High);
    InputSignal::USB_OTG_AVALID.connect_to(&Level::High);

    // ---------- 3. 打开 VBUS 5V（None = 外部常供） ----------
    if let Some(pin) = vbus_pin {
        pin.set_high();
    }

    // ---------- 4. 给 root port 上电 ----------
    // DWC2 的 HPRT.PPWR（bit12）控制端口供电。驱动在中断里也会处理，
    // 但我们用轮询读 HPRT 兜底（WiFi 起来后 USB 中断可能被延迟），
    // 所以这里先把端口电源打开，保证轮询能读到 conn 位。
    // 只置 PPWR，PRTRST/PRTENA 交给驱动，避免抢时序。
    {
        let base = esp_hal::peripherals::USB0::PTR as *const u32;
        let hprt_ptr = unsafe { base.add(0x440 / 4) as *mut u32 };
        unsafe {
            let v = core::ptr::read_volatile(hprt_ptr);
            core::ptr::write_volatile(hprt_ptr, v | (1 << 12));
        }
    }

    // ---------- 5. 挂中断 ----------
    interrupt::bind_handler(esp_hal::peripherals::Interrupt::USB, usb_irq);
    interrupt::enable(esp_hal::peripherals::Interrupt::USB, Priority::max());

    OtgHostInstance {
        regs: regs(),
        state: HOST_STATE.as_host_state(),
        // 256 字是本板实测可用的稳定值（改成 1024 会导致枚举阶段直接卡死）。
        // 驱动会按 rx=total/2、nptx=total/4 切分，bulk OUT 的 TxFIFO 只有
        // 64 字 = 256 字节，而 `write_fifo` 会整包灌入且不检查剩余空间。
        // 所以 payload 必须在**调用方按 MPS 分块**（见 main.rs 的 send_adb_packet!），
        // 不能指望 FIFO 自己扛住 723 字节的公钥。
        fifo_depth_words: 256,
        phy_type: PhyType::InternalFullSpeed,
    }
}

#[handler(priority = Priority::max())]
fn usb_irq() {
    unsafe { on_host_interrupt(regs(), &HOST_STATE.as_host_state()) }
}
