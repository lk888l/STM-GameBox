//! Bounded instrument state, independent of peripheral drivers and display timing.

/// Samples in one complete DMA acquisition and one displayed waveform.
pub const ADC_SAMPLE_COUNT: usize = 128;
/// Nominal conversion rate: 12 MHz ADC clock / (239.5 + 12.5) cycles.
pub const ADC_SAMPLE_RATE_HZ: u32 = 47_619;
/// Largest valid unsigned 12-bit ADC code.
pub const ADC_MAX: u16 = 4_095;
/// First non-reserved seven-bit I2C address.
pub const I2C_FIRST_ADDRESS: u8 = 0x08;
/// Last non-reserved seven-bit I2C address.
pub const I2C_LAST_ADDRESS: u8 = 0x77;
/// Number of addresses in one scan, excluding both reserved ranges.
pub const I2C_ADDRESS_COUNT: u8 = I2C_LAST_ADDRESS - I2C_FIRST_ADDRESS + 1;
/// Number of discovered addresses shown together on the display.
pub const I2C_PAGE_SIZE: u8 = 12;

/// Owned, complete ADC acquisition; never a reference into active DMA memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdcFrame {
    /// Consecutive unsigned ADC codes, in acquisition order.
    pub samples: [u16; ADC_SAMPLE_COUNT],
    /// Within-frame sampling frequency, independent of screen refresh rate.
    pub sample_rate_hz: u32,
}

/// Waveform and presentation state for the ADC scope.
pub struct AdcScope {
    frame: AdcFrame,
    minimum: u16,
    maximum: u16,
    valid: bool,
    held: bool,
    failed: bool,
}

impl Default for AdcScope {
    fn default() -> Self {
        Self {
            frame: AdcFrame {
                samples: [0; ADC_SAMPLE_COUNT],
                sample_rate_hz: ADC_SAMPLE_RATE_HZ,
            },
            minimum: 0,
            maximum: 0,
            valid: false,
            held: false,
            failed: false,
        }
    }
}

impl AdcScope {
    /// Latest valid frame, including while held.
    #[must_use]
    pub const fn frame(&self) -> Option<&AdcFrame> {
        if self.valid { Some(&self.frame) } else { None }
    }

    /// Whether new acquisitions are paused by the user.
    #[must_use]
    pub const fn held(&self) -> bool {
        self.held
    }

    /// Whether the most recent acquisition failed.
    #[must_use]
    pub const fn failed(&self) -> bool {
        self.failed
    }

    /// Inclusive minimum and maximum ADC codes in the latest frame.
    #[must_use]
    pub const fn range(&self) -> (u16, u16) {
        (self.minimum, self.maximum)
    }

    pub(crate) fn restart(&mut self) {
        self.valid = false;
        self.held = false;
        self.failed = false;
    }

    pub(crate) const fn toggle_hold(&mut self) {
        self.held = !self.held;
    }

    pub(crate) fn accept(&mut self, mut frame: AdcFrame) {
        self.minimum = ADC_MAX;
        self.maximum = 0;
        for sample in &mut frame.samples {
            // Keep rendering and statistics bounded even for a faulty adapter.
            *sample = (*sample).min(ADC_MAX);
            self.minimum = self.minimum.min(*sample);
            self.maximum = self.maximum.max(*sample);
        }
        self.frame = frame;
        self.valid = true;
        self.failed = false;
    }

    pub(crate) const fn set_error(&mut self) -> bool {
        let changed = !self.failed;
        self.failed = true;
        changed
    }
}

/// Outcome of an address-only I2C write probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum I2cProbeResult {
    /// A device acknowledged its address.
    Ack,
    /// No device acknowledged; this is an ordinary empty address.
    Nack,
    /// Timeout, stuck bus, or peripheral fault; the scan must stop.
    BusError,
}

/// Allocation-free scan progress and complete seven-bit address bitmap.
#[derive(Default)]
pub struct I2cScan {
    found: [u8; 16],
    count: u8,
    completed: u8,
    offset: u8,
    running: bool,
    failed: bool,
    pending: Option<u8>,
    pending_cancelled: bool,
}

impl I2cScan {
    /// Number of acknowledged addresses; no discoveries are dropped.
    #[must_use]
    pub const fn count(&self) -> u8 {
        self.count
    }

    /// Number of addresses with an ACK or NACK response in this scan.
    #[must_use]
    pub const fn completed(&self) -> u8 {
        self.completed
    }

    /// Whether there are addresses left to probe.
    #[must_use]
    pub const fn running(&self) -> bool {
        self.running
    }

    /// Whether the scan stopped because of a bus fault.
    #[must_use]
    pub const fn failed(&self) -> bool {
        self.failed
    }

    /// Index of the first discovered address currently displayed.
    #[must_use]
    pub const fn offset(&self) -> u8 {
        self.offset
    }

    /// Whether a non-reserved seven-bit address acknowledged.
    #[must_use]
    pub fn contains(&self, address: u8) -> bool {
        (I2C_FIRST_ADDRESS..=I2C_LAST_ADDRESS).contains(&address)
            && self.found[usize::from(address / 8)] & (1 << (address % 8)) != 0
    }

    /// Discovered addresses in increasing order, without an intermediate list.
    pub fn addresses(&self) -> impl Iterator<Item = u8> + '_ {
        (I2C_FIRST_ADDRESS..=I2C_LAST_ADDRESS).filter(|address| self.contains(*address))
    }

    pub(crate) fn restart(&mut self) {
        self.found.fill(0);
        self.count = 0;
        self.completed = 0;
        self.offset = 0;
        self.running = true;
        self.failed = false;
        // An already-dispatched request still owns its result slot. Drain it
        // before dispatching another request, even if both have address 0x08.
        self.pending_cancelled = self.pending.is_some();
    }

    pub(crate) fn cancel(&mut self) {
        self.running = false;
        self.pending_cancelled = self.pending.is_some();
    }

    pub(crate) fn take_request(&mut self) -> Option<u8> {
        if !self.running || self.pending.is_some() {
            return None;
        }
        let address = I2C_FIRST_ADDRESS + self.completed;
        self.pending = Some(address);
        Some(address)
    }

    pub(crate) fn record(&mut self, address: u8, result: I2cProbeResult) -> bool {
        if self.pending != Some(address) {
            return false;
        }
        self.pending = None;
        if core::mem::replace(&mut self.pending_cancelled, false) || !self.running {
            return false;
        }
        if result == I2cProbeResult::BusError {
            self.running = false;
            self.failed = true;
        } else {
            if result == I2cProbeResult::Ack {
                self.found[usize::from(address / 8)] |= 1 << (address % 8);
                self.count += 1;
            }
            self.completed += 1;
            self.running = self.completed < I2C_ADDRESS_COUNT;
        }
        true
    }

    pub(crate) fn scroll(&mut self, forward: bool) -> bool {
        let previous = self.offset;
        self.offset = if forward {
            (self.offset + 4).min(self.count.saturating_sub(I2C_PAGE_SIZE))
        } else {
            self.offset.saturating_sub(4)
        };
        self.offset != previous
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_scan_keeps_every_address_and_skips_reserved_ranges() {
        let mut scan = I2cScan::default();
        scan.restart();
        for address in I2C_FIRST_ADDRESS..=I2C_LAST_ADDRESS {
            assert_eq!(scan.take_request(), Some(address));
            assert_eq!(scan.take_request(), None);
            assert!(scan.record(address, I2cProbeResult::Ack));
            assert!(!scan.record(address, I2cProbeResult::Ack));
        }
        assert_eq!(scan.take_request(), None);
        assert!(!scan.running());
        assert_eq!(scan.completed(), 112);
        assert_eq!(scan.count(), 112);
        assert_eq!(scan.addresses().count(), 112);
        for address in 0..=u8::MAX {
            assert_eq!(scan.contains(address), (0x08..=0x77).contains(&address));
        }
        for _ in 0..40 {
            scan.scroll(true);
        }
        assert_eq!(scan.offset(), 100);
        assert_eq!(scan.addresses().skip(100).last(), Some(0x77));
        for _ in 0..40 {
            scan.scroll(false);
        }
        assert_eq!(scan.offset(), 0);
    }

    #[test]
    fn empty_scan_and_bus_failure_have_different_outcomes() {
        let mut scan = I2cScan::default();
        scan.restart();
        while let Some(address) = scan.take_request() {
            assert!(scan.record(address, I2cProbeResult::Nack));
        }
        assert!(!scan.failed());
        assert_eq!(scan.count(), 0);
        assert_eq!(scan.completed(), I2C_ADDRESS_COUNT);
        scan.restart();
        assert_eq!(scan.take_request(), Some(0x08));
        assert!(scan.record(0x08, I2cProbeResult::BusError));
        assert!(scan.failed());
        assert_eq!(scan.completed(), 0);
        assert_eq!(scan.take_request(), None);
        scan.restart();
        assert!(!scan.failed());
        assert_eq!(scan.take_request(), Some(0x08));
    }

    #[test]
    fn restart_drains_old_request_before_reusing_its_address() {
        let mut scan = I2cScan::default();
        scan.restart();
        assert_eq!(scan.take_request(), Some(0x08));
        assert!(!scan.record(0x09, I2cProbeResult::Ack));
        scan.restart();
        assert_eq!(scan.take_request(), None);
        assert!(!scan.record(0x08, I2cProbeResult::BusError));
        assert!(!scan.failed());
        assert_eq!(scan.count(), 0);
        assert_eq!(scan.take_request(), Some(0x08));
        assert!(scan.record(0x08, I2cProbeResult::Ack));
        assert_eq!(scan.count(), 1);
    }

    #[test]
    fn adc_codes_and_statistics_are_bounded() {
        let mut scope = AdcScope::default();
        assert!(scope.frame().is_none());
        let mut samples = [2_048; ADC_SAMPLE_COUNT];
        samples[0] = 0;
        samples[ADC_SAMPLE_COUNT - 1] = u16::MAX;
        scope.accept(AdcFrame {
            samples,
            sample_rate_hz: 12_345,
        });
        assert_eq!(scope.range(), (0, ADC_MAX));
        assert_eq!(scope.frame().unwrap().samples[127], ADC_MAX);
        assert_eq!(scope.frame().unwrap().sample_rate_hz, 12_345);
        assert!(scope.set_error());
        assert!(!scope.set_error());
        scope.restart();
        assert!(!scope.failed());
        assert!(scope.frame().is_none());
    }
}
