# esp32s3-adb-host

让 **ESP32-S3 自己当 ADB host**：通过 USB OTG 直连安卓手机，在板子上跑完整的
ADB host 协议（CNXN → RSA 认证 → `shell:`），不依赖 PC 上的 `adb`，也不走 WiFi。

与 `esp32s3-adb-proxy` 的区别：那个项目只做 USB bulk ↔ TCP 转发，ADB 协议由 PC 跑；
本项目在 MCU 上自己完成握手与认证。

## 实际效果

```
[adb] -> CNXN 28 字节
[adb] <- AUTH 24 字节            ← 手机要求认证
[adb] <- TOKEN 20 字节           ← 20 字节挑战
[sig]  token=...                 ← 本地 RSA-SHA1 签名
[adb] -> AUTH 256 字节（4 包）   ← 回签名
[adb] <- CNXN 24 字节            ← 手机认了这把 key
[adb] -> OPEN data=31 字节       ← shell:getprop ro.product.model
[adb] <- OKAY → WRTE → CLSE
[adb] shell `getprop ro.product.model` -> 22041211AC
```

手机型号 **22041211AC**（Redmi）由板子通过 USB 直接读出，全程无 PC 参与。

## 结构

```
adb-wire/     纯 no_std 协议层（可在 PC 上跑单测）
  src/lib.rs      报文编解码、AOSP 常量、checksum/magic
  src/session.rs  host 侧状态机：CNXN → AUTH → OPEN → WRTE → CLSE
  tests/          16 个测试：报文布局、完整握手模拟、内嵌私钥验签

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

生成专用密钥（**不要**复用 PC 的 `~/.android/adbkey`）：

```powershell
adb keygen firmware/keys/adbkey
python firmware/tools/gen_key.py    # PEM -> DER，固件内嵌 DER
```

`firmware/keys/adbkey` 与 `adbkey.der` 已在 `.gitignore` 中排除。

首次连接手机上会弹「允许 USB 调试吗」，点允许后
`/data/misc/adb/adb_keys` 会记住这把 key，之后自动免弹窗。

## 协议实现要点（踩过的坑）

依据 AOSP `adb/adb.h`、`adb_auth_host.cpp`、`daemon/auth.cpp`、`protocol.txt`：

1. **大 payload 必须按 MPS 分块发送**（最关键的一个坑）。
   驱动的 `write_fifo` 把整个 buffer 一次性灌进 DWC2 TxFIFO 且**不检查剩余空间**。
   本板 `fifo_depth_words: 256`，驱动按 `total/4` 切分，bulk OUT 的 TxFIFO
   只有 64 字 = **256 字节**。公钥 723 字节整包发会静默丢掉后面 467 字节，
   adbd 拿到残缺公钥后既不解析也不弹窗。改成逐 MPS（64B）发送后立刻正常。

2. **签名 256 字节是 MPS 整数倍，必须补 ZLP**。
   否则总线上没有短包，adbd 的 FunctionFS 无法结束这次 request，
   永远收不到完整签名。公钥 723 字节不是整数倍，不需要补。

3. **USB 必须分两段写**：先 24 字节 `amessage` 头，再 payload。
   合并成一个 transfer 时 adbd 会卡在等 payload。

4. **认证是多轮的**：收到 TOKEN 就用它签名；验签失败设备回**新 TOKEN**，
   必须用新 token **重新签名**（不能复用旧签名）。私钥用尽后才发
   `A_AUTH(RSAPUBLICKEY)`，adbd 收到公钥才会弹授权框。
   部分 ROM 验签失败后不主动发新 token，需要在超时后主动补发公钥。

5. **`SET_CONFIGURATION` 后延时 ~100ms 再发第一个 IN**，否则必失败。

6. **不要用 `with_timeout` 取消 `request_in`**：中途取消会把 DWC2 通道留在
   半完成状态，后续 IN 全是 `BadResponse`；必须 drop 通道并重建。

7. **CNXN 的 `A_VERSION` 用 `0x01000001`**（skip checksum）、
   `arg1` 用 1MB，对齐 PC adb 与 Go libadb。

8. **hub 枚举**：复位后必须等 `PORT_ENABLE=1 && PORT_RESET=0`，
   清 `C_PORT_RESET` / `C_PORT_CONNECTION` 变更位并回读确认，
   再留 150ms 给下游设备恢复。

## USB 相关的其他坑

- **USB0 时钟 guard 必须有**，否则寄存器读写全错、设备不识别
- 板子两个 Type-C 口都是 OTG 口，**CC 下拉导致角色反转**，
  手机插上去会被当成 host；必须用 USB-A 母座或带供电 hub 隔断
- **VBUS 只进不出**，手机侧必须外部供电

## 已知限制

- 手机反复复位后 adbd 会短暂不稳（`SET_CONFIGURATION` / 描述符读取失败），
  重试几轮或拔插一次可恢复
- `fifo_depth_words` 不能调大：改 1024 会导致枚举阶段直接卡死，
  这块板实测只有 256 可用
- 目前只跑单条 `shell:` 命令，还没有实现多路 socket / forward / sync
