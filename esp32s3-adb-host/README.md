# esp32s3-adb-host

让 **ESP32-S3 自己当 ADB host**：通过 USB OTG 直连安卓手机，在板子上跑完整的
ADB host 协议（CNXN → RSA 认证 → `shell:`），不依赖 PC 上的 `adb`，也不走 WiFi。

与 `esp32s3-adb-proxy` 的区别：那个项目只做 USB bulk ↔ TCP 转发，ADB 协议由 PC 跑；
本项目在 MCU 上自己完成握手与认证。

## 结构

```
adb-wire/     纯 no_std 协议层（可在 PC 上跑单测）
  src/lib.rs      报文编解码、AOSP 常量、checksum/magic
  src/session.rs  host 侧状态机：CNXN → AUTH → OPEN → WRTE → CLSE
  tests/          15 个测试：报文布局、完整握手模拟、内嵌私钥验签

firmware/     ESP32-S3 固件（no_std / esp-hal + embassy）
  src/main.rs      主流程、ADB 包收发、认证状态推进
  src/enumerate.rs USB 枚举 + 描述符解析 + **USB Hub 端口遍历**
  src/usb_host.rs  OTG Host 模式初始化（DWC2 寄存器 / 角色信号）
  src/adbkey.rs    RSA-2048 / SHA-1 PKCS#1 v1.5 签名
  keys/            专用 adb 密钥（私钥不入库，仅提交公钥）
```

## 硬件接线

- 板子「UART / COM」口（CH343）接 PC：烧录 + 日志，切 OTG Host 后不会掉
- 板子「USB / OTG」口接手机侧，需要一个 **USB-A 母座**隔断 CC 下拉，
  否则手机看到 5.1k Rd 会自己当主机、角色反转
- 手机侧 VBUS 必须有外部 5V（带供电 hub、或从板子 `5V` 排针供）

## 构建与烧录

```powershell
$env:PATH = "D:\esp32\toolchain\espressif\idf-tools\tools\xtensa-esp-elf\esp-14.2.0_20241119\xtensa-esp-elf\bin;$env:PATH"
cd firmware
cargo build --release
espflash flash --port COM6 --chip esp32s3 target/xtensa-esp32s3-none-elf/release/esp32s3-adb-host
```

协议层测试（不需要硬件）：

```powershell
cd adb-wire
cargo test
```

> `Cargo.lock` 是锁定的，不要删也不要随手 `cargo update`：
> 新版 `esp-rom-sys` 要求 rustc 1.100，而当前 `esp` 工具链是 1.97。

## 密钥

首次使用需生成专用密钥（**不要**复用 PC 的 `~/.android/adbkey`）：

```powershell
adb keygen firmware/keys/adbkey
python firmware/tools/gen_key.py    # PEM -> DER，固件内嵌 DER
```

`firmware/keys/adbkey` 与 `adbkey.der` 已在 `.gitignore` 中排除。

## 协议实现要点（踩过的坑）

依据 AOSP `adb/adb.h`、`adb_auth_host.cpp` 与 `protocol.txt`：

1. **USB 必须分两段写**：先 24 字节 `amessage` 头，再 payload。合并成一个
   transfer 时 adbd 会卡在等 payload，手机一声不响。
2. **大 payload 必须按 MPS 分块**：驱动 `write_fifo` 一次把整个 buffer 灌进
   TxFIFO 且不检查空间，723 字节公钥整包发会溢出。
3. **认证严格两步**：先 `A_AUTH(SIGNATURE)`；验签失败设备回新 token；
   私钥用尽后才发 `A_AUTH(RSAPUBLICKEY)`，adbd 收到公钥才会弹授权框。
   部分 ROM 验签失败后不发新 token，需要在超时后主动补发公钥。
4. **`SET_CONFIGURATION` 后延时 ~100ms 再发第一个 IN**，否则必失败。
5. **不要用 `with_timeout` 取消 `request_in`**：中途取消会把 DWC2 通道留在
   半完成状态，后续 IN 全是 `BadResponse`；必须 drop 通道并重建。
6. **CNXN banner 用 `host::features=...`**，裸 `host::` 会被部分 ROM 拒绝。

## 当前状态

已验证跑通：

```
CNXN(28B) → AUTH 头(24B) → TOKEN(20B) → 签名(256B) → 公钥(723B)
```

即 **USB 枚举、Hub 端口遍历、CNXN、RSA 认证签名、公钥下发全部成功**。

**已知限制**：手机挂在 USB Hub 下游时，公钥发出后手机不应答 IN 令牌
（寄存器实测 `HPRT` 显示 `conn=1 ena=1` 端口正常，`HCINT` 仅 `FRMOR`）。
Full-Speed hub 转发下游事务需要 split transaction，当前 embassy 驱动未实现
`HCCHAR.SPLITEN` / hub 地址 / 端口号，因此 **经 hub 连接时握手会停在最后一步**。

绕开方式：用「Type-C 公 → USB-A 母」直连线连接手机（不经 hub），
并从板子 `5V` 排针给 A 母座供电。

## 后续可做

- fork `embassy-usb-synopsys-otg`，在 `configure_channel` 中支持 hub split transaction
- 把 `SHELL_COMMAND` 做成多条/定时轮询（`input tap`、读电量等）
- 结果通过 USB-Serial-JTAG 或 WiFi 上报，而不只走 UART
