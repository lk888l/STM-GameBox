proc word {address} { return [lindex [read_memory $address 32 1] 0] }
proc byte {address} { return [lindex [read_memory $address 8 1] 0] }
proc assert_view {expected} {
    global CURRENT_VIEW
    set actual [byte $CURRENT_VIEW]
    if {$actual != $expected} { error "expected view=$expected actual=$actual" }
}
proc press {pin} {
    # ODR selects the weak pull resistor only; never change GPIO mode/direction.
    mww 0x40010c10 [expr {1 << ($pin + 16)}]
    sleep 60
    if {([word 0x40010c08] & (1 << $pin)) != 0} { error "PB$pin external pull-up prevents injection" }
    mww 0x40010c10 [expr {1 << $pin}]
    sleep 350
    if {([word 0x40010c08] & (1 << $pin)) == 0} { error "PB$pin is still held" }
}
proc scan_result {probes errors} {
    if {$errors == 0 && $probes != 112} { error "scan did not finish within deadline: probes=$probes" }
    if {$errors > 0 && ($probes < 1 || $probes > 112)} { error "invalid failed scan progress: probes=$probes" }
}
init
set failure [catch {
    halt
    verify_image {@ELF@}
    reset run
    sleep 1500
    foreach pin {7 5 6 4 12 13 14 15} {
        set cr [word [expr {0x40010c00 + ($pin / 8) * 4}]]
        if {(($cr >> (($pin % 8) * 4)) & 15) != 8} { error "PB$pin is not a pull input" }
        if {([word 0x40010c0c] & (1 << $pin)) == 0} { error "PB$pin is not pulled up" }
        if {([word 0x40010c08] & (1 << $pin)) == 0} { error "PB$pin physically held; release controls" }
    }
    assert_view 0
    press 4
    press 14
    assert_view 2
    for {set i 0} {$i < 4} {incr i} { press 5 }
    press 14
    assert_view 16
    set running_before [word $ADC_COMPLETED_FRAMES]
    sleep 500
    set adc_frames [expr {[word $ADC_COMPLETED_FRAMES] - $running_before}]
    if {$adc_frames < 1} { error "ADC frames did not advance" }
    press 14
    sleep 150
    set held_before [word $ADC_COMPLETED_FRAMES]
    sleep 300
    set held_frames [expr {[word $ADC_COMPLETED_FRAMES] - $held_before}]
    if {$held_frames != 0} { error "ADC continues while held" }
    # Held acquisition makes these three reads coherent without halting the MCU.
    set adc_min [word $ADC_LAST_MIN]
    set adc_max [word $ADC_LAST_MAX]
    set adc_mean [word $ADC_LAST_MEAN]
    if {$adc_min > $adc_mean || $adc_mean > $adc_max || $adc_max > 4095} { error "ADC codes/statistics out of range" }
    press 14
    set resume_before [word $ADC_COMPLETED_FRAMES]
    sleep 500
    set resumed_frames [expr {[word $ADC_COMPLETED_FRAMES] - $resume_before}]
    if {$resumed_frames < 1} { error "ADC did not resume" }
    press 15
    assert_view 2
    set left_before [word $ADC_COMPLETED_FRAMES]
    sleep 300
    set left_frames [expr {[word $ADC_COMPLETED_FRAMES] - $left_before}]
    if {$left_frames != 0} { error "ADC remains active outside app" }

    set probes_before [word $I2C_PROBES]
    set acks_before [word $I2C_ACKS]
    set errors_before [word $I2C_SCAN_ERRORS]
    press 5
    press 14
    assert_view 17
    sleep 2000
    assert_view 17
    set probes [expr {[word $I2C_PROBES] - $probes_before}]
    set acks [expr {[word $I2C_ACKS] - $acks_before}]
    set errors [expr {[word $I2C_SCAN_ERRORS] - $errors_before}]
    scan_result $probes $errors
    if {$acks > $probes} { error "I2C ACK count exceeds probe count" }
    if {$errors > 0} { echo "I2C_BUS_ERROR: check external pullups and wiring; a valid bus was not verified" }
    set retry_before [word $I2C_PROBES]
    set retry_errors_before [word $I2C_SCAN_ERRORS]
    press 14
    sleep 2000
    assert_view 17
    set retry_probes [expr {[word $I2C_PROBES] - $retry_before}]
    set retry_errors [expr {[word $I2C_SCAN_ERRORS] - $retry_errors_before}]
    scan_result $retry_probes $retry_errors
    press 15
    assert_view 2
    press 15
    assert_view 0
    set adc_errors [word $ADC_ERRORS]
    set oled_errors [word $OLED_ERRORS]
    set input_drops [word $DROPPED_KEY_EVENTS]
    set uart_drops [word $DROPPED_UART_EVENTS]
    echo "INSTRUMENT_METRICS adc_frames=$adc_frames held_frames=$held_frames resumed_frames=$resumed_frames left_frames=$left_frames adc_min=$adc_min adc_max=$adc_max adc_mean=$adc_mean adc_errors=$adc_errors i2c_probes=$probes i2c_acks=$acks i2c_errors=$errors retry_probes=$retry_probes retry_errors=$retry_errors oled_errors=$oled_errors input_drops=$input_drops uart_drops=$uart_drops"
    if {$adc_errors != 0 || $oled_errors != 0 || $input_drops != 0 || $uart_drops != 0} { error "peripheral errors or dropped input events" }
} reason]
# Reset restores every input pull on success, assertion failure, or SWD error.
set cleanup_failure [catch { reset run } cleanup_reason]
if {$cleanup_failure} {
    set failure 1
    set reason "cleanup reset failed: $cleanup_reason"
}
if {$failure} { echo "INSTRUMENT_REGRESSION_ERROR $reason" } else { echo "INSTRUMENT_REGRESSION_COMPLETE" }
shutdown
