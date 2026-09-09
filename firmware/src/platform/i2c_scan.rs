//! Bounded, address-only probing of the remapped I²C1 bus on PB8/PB9.
//!
//! Embassy 0.6's F1 write path starts DMA and waits for BTF even for an empty
//! buffer, so an empty HAL write is not a valid probe. As in ST's STM32F1
//! HAL_I2C_IsDeviceReady, STOP is requested at ADDR before clearing that flag:
//! only the address byte is written to DR here (RM0008, I²C master mode).
//! Register access is confined to the bus owner's exclusive mutable borrow;
//! the OLED variant uses this between completed display/DMA transactions.

use embassy_stm32::pac;
use embassy_time::{Duration, Instant, Timer};
use gamebox_core::instruments::I2cProbeResult;

/// Complete one address, including bus-idle and STOP waits, within this budget.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(5);
const BUS_PINS: u32 = (1 << 8) | (1 << 9);

#[cfg(not(feature = "oled-i2c"))]
pub use dedicated::{Resources, Scanner};

#[cfg(not(feature = "oled-i2c"))]
mod dedicated {
    use embassy_stm32::{Peri, bind_interrupts, dma, i2c, mode::Async, peripherals, time::Hertz};

    use super::{I2cProbeResult, PROBE_TIMEOUT, probe_address};

    bind_interrupts!(struct Irqs {
        I2C1_EV => i2c::EventInterruptHandler<peripherals::I2C1>;
        I2C1_ER => i2c::ErrorInterruptHandler<peripherals::I2C1>;
        DMA1_CHANNEL6 => dma::InterruptHandler<peripherals::DMA1_CH6>;
        DMA1_CHANNEL7 => dma::InterruptHandler<peripherals::DMA1_CH7>;
    });

    /// Resources unused by the SPI display; pins require external 3.3 V pullups.
    pub struct Resources<'d> {
        /// I²C1 peripheral.
        pub i2c: Peri<'d, peripherals::I2C1>,
        /// Remapped SCL.
        pub scl: Peri<'d, peripherals::PB8>,
        /// Remapped SDA.
        pub sda: Peri<'d, peripherals::PB9>,
        /// TX DMA resource retained by the bus owner.
        pub tx_dma: Peri<'d, peripherals::DMA1_CH6>,
        /// RX DMA resource required by the HAL constructor.
        pub rx_dma: Peri<'d, peripherals::DMA1_CH7>,
    }

    /// Single owner of the dedicated 100 kHz bus in the SPI display build.
    pub struct Scanner<'d> {
        _bus: i2c::I2c<'d, Async, i2c::Master>,
    }

    impl<'d> Scanner<'d> {
        /// Configure I²C1 and retain all its resources for this owner's lifetime.
        pub fn new(resources: Resources<'d>) -> Self {
            let mut config = i2c::Config::default();
            config.frequency = Hertz(100_000);
            config.timeout = PROBE_TIMEOUT;
            Self {
                _bus: i2c::I2c::new(
                    resources.i2c,
                    resources.scl,
                    resources.sda,
                    resources.tx_dma,
                    resources.rx_dma,
                    Irqs,
                    config,
                ),
            }
        }

        /// Probe a nonreserved seven-bit address without sending a payload.
        pub async fn probe(&mut self, address: u8) -> I2cProbeResult {
            probe_address(address).await
        }
    }
}

/// The caller must exclusively own I²C1 and have dropped every HAL/DMA future.
/// Kept internal to the platform so UI/application code cannot bypass ownership.
pub(super) async fn probe_address(address: u8) -> I2cProbeResult {
    if !(0x08..=0x77).contains(&address) {
        return I2cProbeResult::BusError;
    }

    let bus = pac::I2C1;
    bus.cr2().modify(|r| {
        r.set_dmaen(false);
        r.set_itbufen(false);
        r.set_itevten(false);
        r.set_iterren(false);
    });
    // This guard also releases a half-finished probe if its future is cancelled.
    let mut guard = RecoveryGuard(true);
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut phase = Phase::Idle;
    let mut result = I2cProbeResult::BusError;

    loop {
        let status = bus.sr1().read();
        if status.berr() || status.arlo() || status.ovr() || status.timeout() || status.pecerr() {
            return I2cProbeResult::BusError;
        }
        match phase {
            Phase::Idle => {
                if !bus.sr2().read().busy() && !bus.cr1().read().stop() && lines_high() {
                    bus.sr1().write(|r| r.0 = 0);
                    bus.cr1().modify(|r| r.set_start(true));
                    phase = Phase::Start;
                }
            }
            Phase::Start => {
                if status.start() {
                    // SR1 read above, then DR write, clears SB. R/W=0.
                    bus.dr().write(|r| r.set_dr(address << 1));
                    phase = Phase::Address;
                }
            }
            Phase::Address => {
                if status.addr() {
                    // Request STOP while ADDR still stretches SCL; clearing
                    // ADDR then releases the address-only transfer to finish.
                    cortex_m::interrupt::free(|_| {
                        bus.cr1().modify(|r| r.set_stop(true));
                        let _ = bus.sr2().read();
                    });
                    result = I2cProbeResult::Ack;
                    phase = Phase::Stop;
                } else if status.af() {
                    bus.cr1().modify(|r| r.set_stop(true));
                    bus.sr1().write(|r| {
                        r.0 = !0;
                        r.set_af(false);
                    });
                    result = I2cProbeResult::Nack;
                    phase = Phase::Stop;
                }
            }
            Phase::Stop => {
                if !bus.cr1().read().stop() && !bus.sr2().read().busy() && lines_high() {
                    guard.0 = false;
                    return result;
                }
            }
        }
        if Instant::now() >= deadline {
            return I2cProbeResult::BusError;
        }
        // Cooperative polling avoids occupying the executor while a device
        // stretches SCL. Normal probes take a few hundred microseconds.
        Timer::after_micros(100).await;
    }
}

enum Phase {
    Idle,
    Start,
    Address,
    Stop,
}

struct RecoveryGuard(bool);

impl Drop for RecoveryGuard {
    fn drop(&mut self) {
        if self.0 {
            recover_bus();
        }
    }
}

fn lines_high() -> bool {
    pac::GPIOB.idr().read().0 & BUS_PINS == BUS_PINS
}

/// Restore the current 100/400 kHz timing after timeout or a cancelled operation.
/// Only the I²C1 owner may call this after all transfer futures have been dropped.
pub(super) fn recover_bus() {
    cortex_m::interrupt::free(|_| {
        let bus = pac::I2C1;
        let gpio = pac::GPIOB;
        let frequency = bus.cr2().read().freq();
        let ccr = bus.ccr().read();
        let trise = bus.trise().read();
        bus.cr1().write(|r| r.set_pe(false));
        bus.cr2().write(|r| r.set_freq(frequency));

        // ES096 §2.8.7: SWRST alone cannot unlock the analog-filter BUSY latch.
        // Apply its open-drain SDA/SCL transition sequence only when both
        // released lines are high. A physical short/missing pullup stays an
        // explicit BusError; no unbounded wait or push-pull drive is used.
        let pin_config = gpio.cr(1).read().0 & 0xff;
        gpio.bsrr().write(|r| r.0 = BUS_PINS);
        gpio.cr(1).modify(|r| r.0 = (r.0 & !0xff) | 0x66);
        cortex_m::asm::delay(360);
        if lines_high() {
            gpio.brr().write(|r| r.set_br(9, true));
            cortex_m::asm::delay(360);
            if gpio.idr().read().0 & (1 << 9) == 0 {
                gpio.brr().write(|r| r.set_br(8, true));
                cortex_m::asm::delay(360);
                if gpio.idr().read().0 & (1 << 8) == 0 {
                    gpio.bsrr().write(|r| r.set_bs(8, true));
                    cortex_m::asm::delay(360);
                    if gpio.idr().read().0 & (1 << 8) != 0 {
                        gpio.bsrr().write(|r| r.set_bs(9, true));
                        cortex_m::asm::delay(360);
                    }
                }
            }
        }
        gpio.bsrr().write(|r| r.0 = BUS_PINS);
        gpio.cr(1).modify(|r| r.0 = (r.0 & !0xff) | pin_config);
        bus.cr1().write(|r| r.set_swrst(true));
        bus.cr1().write(|r| r.set_swrst(false));
        bus.cr2().write(|r| r.set_freq(frequency));
        bus.ccr().write(|r| *r = ccr);
        bus.trise().write(|r| *r = trise);
        bus.cr1().write(|r| r.set_pe(true));
    });
}
