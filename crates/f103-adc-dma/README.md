# STM32F103 ADC1 DMA boundary

Embassy STM32 0.6.0's F1 ADC implementation provides calibrated single
conversions but does not expose ADC DMA. This crate adds the missing operation
without changing the HAL or allowing unsafe code in the firmware/application.

`Sampler` owns a previously calibrated `Adc<ADC1>`, PA0 configured as analog,
DMA1 channel 1, and an exclusive static 128-halfword buffer. Its one unsafe
operation calls Embassy's low-level DMA read API with ADC1 DR as a fixed source.
The adjacent safety comment records the ownership, alignment, lifetime,
transfer length, interrupt and cancellation invariants.

Frames use normal (non-circular) DMA, so completed data cannot be overwritten.
No CPU interrupt runs per sample. At ADCCLK = 12 MHz, sample time 239.5 cycles
and conversion time 12.5 cycles give 47,619.0476 samples/s and a 2.688 ms burst.
The public rate is rounded down to 47,619 Hz. Frames are separate acquisitions,
not one uninterrupted recording. The platform owner task chooses frame cadence.
The rate calculation applies the live RCC ADCPRE divisor to Embassy 0.6's
ADC1 clock metadata, which reports the 72 MHz APB2 bus clock on STM32F103.

The conversion owns its ADC/DMA stop guard before its Embassy transfer field.
Rust drops those fields in declaration order. Completion, timeout and future
cancellation therefore stop ADC requests, disable DMA, wait for its disabled
state, and fence RAM before any frame is returned. The scratch buffer is static
and never exposed: even a forgotten future cannot DMA into a freed stack frame.
The next capture and sampler drop defensively stop an abandoned transfer.

Hardware references:

- [ST RM0008](https://www.st.com/resource/en/reference_manual/rm0008-stm32f101xx-stm32f102xx-stm32f103xx-advanced-arm-based-32-bit-mcus-stmicroelectronics.pdf),
  ADC regular conversions, continuous mode, calibration, DMA and ADC registers;
  DMA normal mode and DMA1 request mapping (ADC1 → channel 1).
- [STM32F103x8/xB datasheet](https://www.st.com/resource/en/datasheet/stm32f103c8.pdf),
  PA0/ADC12_IN0 pin assignment and ADC electrical characteristics.
- Pinned `embassy-stm32-0.6.0/src/adc/f1.rs` supplies initial calibration;
  `src/dma/dma_bdma.rs` supplies normal transfer configuration, completion
  interrupt, cancellation, channel disable and memory fences.

PA0 input must stay between GND and VDDA (nominally 3.3 V). The app displays
unsigned 12-bit ADC codes from 0 to 4095, including the frame minimum and
maximum. Input source impedance, antialias filtering and external signal
conditioning remain board-level concerns.
