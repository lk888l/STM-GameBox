# ADC / I²C 应用验证记录

日期：2026-09-09。设备 STM32F103C8T6，指定 ST-Link 序列号
`01380173524300183638414B`。在现有 `d9fe2cd` 工作区基础上加入两个 Tools 应用；
本记录对应下列 ELF SHA-256，不能用于声称其他构建已通过实机验证。

| 固件 | ELF SHA-256 | Flash / 静态 SRAM |
| --- | --- | --- |
| SPI Release | `719A84D1DDFA8B259514F83A79F46FBF8FA19B4823C09377A83C61F276E21C4C` | 60,608 / 7,144 B |
| I²C Release | `72B6D8EA4975AF8400CD96622DED7A00F97ABB8547DBD7BBCE4AEB77B2267C38` | 61,792 / 7,288 B |

程序区仍为 63,488 B，设置占最后两个 1 KiB 页，没有扩大芯片内存或侵占设置。
调试及发布的两种显示版本均构建、导出和校验通过。`cargo xtask ci` 通过，包括格式、
主机和 MCU Clippy（警告视为错误）、57 项 core 测试、OLED/xtask 测试，以及产物回归。

## 实机链路

两版分别经 `probe-rs download --verify --restore-unwritten` 烧录；随后
`cargo xtask instruments` 首先核对板内固件与 ELF，再以 GPIO 输入弱上下拉切换模拟按键。
测试没有把按键引脚改为输出。设备最后恢复 SPI Release 并复位运行。

| 项目 | SPI | I²C 共用 OLED 总线 |
| --- | --- | --- |
| Tools → ADC Scope / I2C Scan / Back 导航 | 通过 | 通过 |
| ADC 500 ms 内新增完整 DMA 帧 | 10 | 10 |
| 冻结观察窗口新增帧 | 0 | 0 |
| 继续后 500 ms 内新增帧 | 11 | 11 |
| 退出后新增帧 | 0 | 0 |
| 正常采样错误 | 0 | 0 |
| 扫描及重扫各完成地址数 | 112 | 112 |
| 每次扫描 ACK 设备数 | 1 | 1 |
| I²C 扫描错误 | 0 | 0 |
| OLED 错误、输入/UART 队列丢包 | 全部 0 | 全部 0 |

屏幕帧缓冲中确认地址为 **0x3C**。SPI 屏幕构建使用独立 100 kHz I²C1，I²C 屏幕
构建使用现有 400 kHz I²C1；共用版本的探测与 OLED 刷新能同时持续工作且无传输错误。
ADC 冻结后的完整帧缓冲确认 PA0、HOLD、**47619 Hz**、RAW、最小/最大值和波形可读。
这些是 MCU 内存中的真实渲染结果，没有用模拟波形代替实机读数。

最终 SPI 版八键回归全部通过：每键 30 次按下和松开均识别，共 240 次；最大物理扫描
间隔 7,647 µs，Pressed 最大送达延迟 1 ms，输入/UART 丢包及 OLED 错误均为 0。
该项验证 GPIO→去抖→应用链路，不代替机械按键接触可靠性测试。

额外故障验证：仅屏蔽 NVIC 的 DMA1 Channel 1 完成中断 250 ms，ADC 报告 4 次超时；
恢复该中断后 300 ms 内产生 7 个完整帧。故障测试后复位清除注入状态，恢复普通应用。
完成 DMA 的源地址读回为 ADC1 DR `0x4001244C`，剩余计数为 0。

烧录前后设置页备份 SHA-256 完全一致：
`1A9CFD9D44B94F189029C4DC0E71EF7C7430675DC4D709C1650F97E72BA5B37C`。
ST-Link 报告约 1.04 V 的已知电压误报；芯片识别、Flash 写后校验、SRAM/外设访问
及正常运行验证均成功。本次没有独立测量电源电压。

## 复现和证据

按 [实机验收清单](hardware-validation.md) 使用：

~~~sh
cargo xtask ci
cargo xtask instruments --probe 01380173524300183638414B
cargo xtask instruments --probe 01380173524300183638414B --elf artifacts/firmware/gamebox-f103-i2c.elf --output-dir target/instrument-regression-i2c
cargo xtask buttons --probe 01380173524300183638414B
~~~

硬件命令要求已烧录与 `--elf` 相同的固件。生成日志与 JSON 位于
`target/instrument-regression/`、`target/instrument-regression-i2c/`；额外的屏幕帧缓冲、
PNG、设置备份和故障日志位于 `target/instrument-validation/`。生成物按仓库惯例不入 Git。

## 验证范围

PA0 当前输入的读数不能充当精度校准。本次没有连接标准信号源、独立示波器或逻辑分析仪，
因此尚未测量模拟精度、实际转换间隔误差、频响，以及总线线上的波形。
固定帧内采样率由读取到的 RCC ADCPRE 与 ADC 采样时间推导；每帧 128 点、约 2.69 ms，
帧间有间隔，没有触发同步和抗混叠滤波。I²C 卡低电气故障尚未通过外部接线注入；
错误/空结果区分、取消和完整地址容量已由主机测试覆盖。
机械触点、OLED 实体可见效果及模拟标准信号项目仍按验收清单人工确认。
