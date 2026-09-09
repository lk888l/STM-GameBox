//! Single-owner ADC scope service; inactive apps do not acquire samples.

use core::sync::atomic::{AtomicU32, Ordering};

use embassy_futures::select::{Either, select};
use embassy_stm32::{
    Peri,
    adc::Adc,
    bind_interrupts, dma,
    peripherals::{ADC1, DMA1_CH1, PA0},
};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Instant, Timer};
use f103_adc_dma::Sampler;
use gamebox_core::instruments::{ADC_SAMPLE_COUNT, AdcFrame};
use static_cell::StaticCell;

bind_interrupts!(struct Irqs {
    DMA1_CHANNEL1 => dma::InterruptHandler<DMA1_CH1>;
});

const FRAME_INTERVAL: Duration = Duration::from_millis(50);
const _: () = assert!(ADC_SAMPLE_COUNT == f103_adc_dma::SAMPLE_COUNT);
static SAMPLE_MEMORY: StaticCell<[u16; ADC_SAMPLE_COUNT]> = StaticCell::new();

/// Latest UI request: acquire while the scope is visible and running.
pub static ADC_ENABLED: Signal<CriticalSectionRawMutex, bool> = Signal::new();
/// Latest complete frame; slow rendering replaces rather than queues frames.
pub static ADC_FRAMES: Signal<CriticalSectionRawMutex, Result<AdcFrame, ()>> = Signal::new();
/// Completed DMA frames, observable through SWD without logging each frame.
pub static ADC_COMPLETED_FRAMES: AtomicU32 = AtomicU32::new(0);
/// Failed or timed-out captures.
pub static ADC_ERRORS: AtomicU32 = AtomicU32::new(0);
/// Lowest ADC code in the latest complete frame.
#[used]
pub static ADC_LAST_MIN: AtomicU32 = AtomicU32::new(0);
/// Highest ADC code in the latest complete frame.
#[used]
pub static ADC_LAST_MAX: AtomicU32 = AtomicU32::new(0);
/// Mean ADC code in the latest complete frame.
#[used]
pub static ADC_LAST_MEAN: AtomicU32 = AtomicU32::new(0);

/// Own PA0, calibrated ADC1 and DMA1 channel 1 for the task's lifetime.
///
/// Main transfers its startup entropy ADC owner here after its last single
/// conversion. The idle task sleeps on a signal. Leaving or pausing the scope
/// cancels an in-flight burst and clears unpublished data from that session.
#[embassy_executor::task]
pub async fn adc_task(
    adc: Adc<'static, ADC1>,
    pin: Peri<'static, PA0>,
    dma: Peri<'static, DMA1_CH1>,
) {
    let mut sampler = Sampler::new(
        adc,
        pin,
        dma,
        Irqs,
        SAMPLE_MEMORY.init([0; ADC_SAMPLE_COUNT]),
    );
    let sample_rate_hz = sampler.sample_rate_hz();
    let mut enabled = false;
    loop {
        if !enabled {
            ADC_FRAMES.reset();
            enabled = ADC_ENABLED.wait().await;
            continue;
        }
        let frame_started = Instant::now();
        let result = match select(ADC_ENABLED.wait(), sampler.capture()).await {
            Either::First(request) => {
                enabled = request;
                continue;
            }
            Either::Second(result) => result,
        };
        // The latest control request wins if capture and navigation completed
        // together. Never publish a partial frame or a stopped session's data.
        if let Some(request) = ADC_ENABLED.try_take() {
            enabled = request;
            if !enabled {
                continue;
            }
        }
        match result {
            Ok(samples) => {
                let mut min = u16::MAX;
                let mut max = 0_u16;
                let mut sum = 0_u32;
                for sample in &samples {
                    min = min.min(*sample);
                    max = max.max(*sample);
                    sum += u32::from(*sample);
                }
                ADC_LAST_MIN.store(u32::from(min), Ordering::Relaxed);
                ADC_LAST_MAX.store(u32::from(max), Ordering::Relaxed);
                ADC_LAST_MEAN.store(sum / ADC_SAMPLE_COUNT as u32, Ordering::Relaxed);
                ADC_COMPLETED_FRAMES.fetch_add(1, Ordering::Relaxed);
                ADC_FRAMES.signal(Ok(AdcFrame {
                    samples,
                    sample_rate_hz,
                }));
            }
            Err(_) => {
                ADC_ERRORS.fetch_add(1, Ordering::Relaxed);
                ADC_FRAMES.signal(Err(()));
            }
        }
        // Each burst starts at most once per 50 ms. If the executor was delayed,
        // skip missed frames instead of accumulating immediately-ready work.
        if let Either::First(request) = select(
            ADC_ENABLED.wait(),
            Timer::at((frame_started + FRAME_INTERVAL).max(Instant::now())),
        )
        .await
        {
            enabled = request;
        }
    }
}
