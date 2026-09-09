#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(missing_docs)]

//! The small hardware boundary missing from Embassy STM32 0.6's F1 ADC driver.
//!
//! ADC1, PA0, DMA1 channel 1 and a private static buffer have one owner. The
//! application receives a copy only after normal-mode DMA has stopped. See
//! `README.md` for register references and the single unsafe operation's audit.

use core::{
    future::Future,
    pin::Pin,
    sync::atomic::{Ordering, fence},
    task::{Context, Poll},
};

use embassy_stm32::{
    Peri,
    adc::{Adc, SampleTime},
    dma::{self, Channel, Transfer},
    gpio::Flex,
    interrupt::typelevel::{Binding, DMA1_CHANNEL1},
    pac,
    peripherals::{ADC1, DMA1_CH1, PA0},
    rcc,
};
use embassy_time::{Duration, Timer, with_timeout};

/// Number of consecutive conversions in one normal-mode DMA transfer.
pub const SAMPLE_COUNT: usize = 128;
/// 239.5 sampling cycles plus 12.5 conversion cycles for 12-bit F1 ADC.
const CONVERSION_CYCLES: u32 = 252;
/// Generous bound around a 2.688 ms burst at the board's 12 MHz ADC clock.
const CAPTURE_TIMEOUT: Duration = Duration::from_millis(20);

/// Capture failure; no partial or previous buffer is exposed on failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The complete-buffer DMA interrupt did not arrive within the deadline.
    Timeout,
}

/// Exclusive ADC1 channel 0 sampler using DMA1 channel 1.
///
/// `Adc::new` performs the required power-on reset/calibration before ownership
/// reaches this adapter. Retaining that driver also retains the ADC RCC clock.
/// PA0 is placed in analog mode, disabling its digital input and pull resistors.
pub struct Sampler {
    _adc: Adc<'static, ADC1>,
    _pin: Flex<'static>,
    dma: Channel<'static>,
    samples: &'static mut [u16; SAMPLE_COUNT],
    sample_rate_hz: u32,
}

impl Sampler {
    /// Take calibrated ADC1, PA0, its fixed DMA channel, and private static RAM.
    ///
    /// The buffer must remain exclusively owned by this sampler for its entire
    /// lifetime. Consuming a static mutable reference enforces that condition,
    /// including if a caller leaks a polled capture future with `mem::forget`.
    pub fn new(
        adc: Adc<'static, ADC1>,
        pin: Peri<'static, PA0>,
        dma: Peri<'static, DMA1_CH1>,
        irq: impl Binding<DMA1_CHANNEL1, dma::InterruptHandler<DMA1_CH1>> + 'static,
        samples: &'static mut [u16; SAMPLE_COUNT],
    ) -> Self {
        let mut pin = Flex::new(pin);
        pin.set_as_analog();
        stop_hardware();
        // Embassy 0.6's generated F103 ADC1 RCC metadata reports its APB2
        // register-bus clock, not ADCCLK. Apply the live ADCPRE setting before
        // deriving the conversion rate (72 MHz / 6 / 252 = 47,619 samples/s).
        let adc_divider = match pac::RCC.cfgr().read().adcpre() {
            pac::rcc::vals::Adcpre::DIV2 => 2,
            pac::rcc::vals::Adcpre::DIV4 => 4,
            pac::rcc::vals::Adcpre::DIV6 => 6,
            pac::rcc::vals::Adcpre::DIV8 => 8,
        };
        Self {
            _adc: adc,
            _pin: pin,
            dma: Channel::new(dma, irq),
            samples,
            sample_rate_hz: rcc::frequency::<ADC1>().0 / adc_divider / CONVERSION_CYCLES,
        }
    }

    /// Hardware sampling rate, rounded down to whole samples per second.
    ///
    /// At the board's 12 MHz ADC clock this is 47,619 samples/s. Each burst has
    /// uniform hardware timing; gaps between independent frames are not sampled.
    #[must_use]
    pub const fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    /// Capture 128 consecutive 12-bit samples with a 20 ms completion deadline.
    ///
    /// The ADC clocks each conversion; only the DMA transfer-complete interrupt
    /// wakes the executor. Normal DMA stops after 128 halfwords and cannot wrap
    /// over samples while the application copies or renders them. Dropping this
    /// future stops the ADC and DMA before releasing any buffer borrow.
    pub async fn capture(&mut self) -> Result<[u16; SAMPLE_COUNT], Error> {
        // Also recovers safely after a caller forgets a partially-polled future.
        // The scratch buffer is static, private, and is never read before this.
        stop_hardware();
        let stop = StopOnDrop;
        let adc = pac::ADC1;
        adc.cr1().write(|register| {
            register.set_scan(false);
            register.set_eocie(false);
        });
        adc.sqr1().write(|register| register.set_l(0));
        adc.sqr3().write(|register| register.set_sq(0, 0));
        adc.smpr2()
            .modify(|register| register.set_smp(0, SampleTime::CYCLES239_5));
        adc.sr().write(|_| {});
        adc.cr2().write(|register| {
            register.set_adon(true);
            register.set_extsel(7); // RM0008: SWSTART regular trigger.
            register.set_exttrig(true);
            register.set_cont(true);
            register.set_dma(true);
        });
        // F103 datasheet tSTAB is 1 us; a 3 us asynchronous wait supplies margin.
        // Calibration registers are retained when ADON is cleared between bursts.
        Timer::after_micros(3).await;

        // SAFETY: ADC1 and its hard-wired DMA1_CH1 token are owned by self. DR is
        // the valid, aligned halfword ADC data register. DMA writes only this
        // exclusively owned, static, 128-halfword SRAM buffer. Default transfer
        // options are non-circular, memory-incrementing and halfword-sized; the
        // completion interrupt is bound by the constructor's type requirement.
        // Conversion drops its stop guard before Transfer, whose Drop disables
        // the channel and fences memory. No buffer data is accessed until both
        // guards have dropped, on success, timeout, or cancellation. Static RAM
        // additionally remains valid if the future is forgotten instead of dropped.
        let transfer = unsafe {
            self.dma.read(
                (),
                adc.dr().as_ptr().cast::<u16>(),
                self.samples,
                Default::default(),
            )
        };
        let conversion = Conversion {
            _stop: stop,
            transfer,
        };
        adc.cr2().modify(|register| register.set_swstart(true));
        with_timeout(CAPTURE_TIMEOUT, conversion)
            .await
            .map_err(|_| Error::Timeout)?;
        Ok(*self.samples)
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        stop_hardware();
    }
}

struct StopOnDrop;

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        stop_hardware();
    }
}

// Struct fields drop in declaration order: stop requests and the DMA channel
// first, then let Embassy's Transfer perform its own stop and memory fence.
struct Conversion<'a> {
    _stop: StopOnDrop,
    transfer: Transfer<'a>,
}

impl Future for Conversion<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().transfer).poll(cx)
    }
}

fn stop_hardware() {
    pac::ADC1.cr1().modify(|register| register.set_eocie(false));
    pac::ADC1.cr2().modify(|register| {
        register.set_adon(false);
        register.set_dma(false);
        register.set_cont(false);
        register.set_swstart(false);
    });
    // F1 DMA channel disable takes effect at the end of an in-flight transfer.
    // Waiting for EN=0 precedes both the acquire fence and any buffer access.
    let channel = pac::DMA1.ch(0);
    channel.cr().modify(|register| register.set_en(false));
    while channel.cr().read().en() {
        core::hint::spin_loop();
    }
    // Clear flags before the next HAL configure resets its completion counter.
    // A delayed IRQ from a cancelled/finished burst must not complete a new one.
    pac::DMA1.ifcr().write(|register| {
        register.set_tcif(0, true);
        register.set_htif(0, true);
        register.set_teif(0, true);
    });
    fence(Ordering::SeqCst);
}
