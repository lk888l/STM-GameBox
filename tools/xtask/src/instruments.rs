use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use clap::Args;

use crate::{
    artifacts,
    tooling::{self, Llvm},
};

const ADC_SYMBOLS: &[&str] = &[
    "ADC_COMPLETED_FRAMES",
    "ADC_ERRORS",
    "ADC_LAST_MIN",
    "ADC_LAST_MAX",
    "ADC_LAST_MEAN",
];
const SERVICE_SYMBOLS: &[&str] = &[
    "CURRENT_VIEW",
    "I2C_PROBES",
    "I2C_ACKS",
    "I2C_SCAN_ERRORS",
    "OLED_ERRORS",
    "DROPPED_KEY_EVENTS",
    "DROPPED_UART_EVENTS",
];

#[derive(Args)]
pub struct InstrumentArgs {
    /// Explicit ST-Link serial; no automatic probe selection or flashing.
    #[arg(long, value_parser = serial)]
    probe: String,
    /// Must match the image already flashed on the selected device.
    #[arg(long, default_value = "artifacts/firmware/gamebox-f103-spi.elf")]
    elf: PathBuf,
    #[arg(long, default_value = "target/instrument-regression")]
    output_dir: PathBuf,
    /// Validate ELF symbols and generate Tcl without opening the probe.
    #[arg(long)]
    dry_run: bool,
}

fn serial(text: &str) -> std::result::Result<String, String> {
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        Ok(text.to_owned())
    } else {
        Err("use the ST-Link's alphanumeric serial number".into())
    }
}

fn tcl_path(path: &Path) -> Result<String> {
    let text = path
        .to_str()
        .context("OpenOCD paths must be UTF-8")?
        .replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    ensure!(
        !text.contains(['{', '}', '\r', '\n']),
        "unsupported characters in OpenOCD path"
    );
    Ok(format!("{{{text}}}"))
}

fn symbols(output: &str) -> Result<BTreeMap<String, u32>> {
    let mut result = BTreeMap::new();
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        let Some(address) = fields.next() else {
            continue;
        };
        let _kind = fields.next();
        let Some(name) = fields.next() else { continue };
        let name = if let Some(name) = name.strip_prefix("gamebox_f103_firmware::platform::adc::") {
            let name = name.split("::").next().unwrap_or(name);
            ADC_SYMBOLS.contains(&name).then_some(name)
        } else if let Some(name) = name.strip_prefix("gamebox_f103_firmware::services::") {
            let name = name.split("::").next().unwrap_or(name);
            SERVICE_SYMBOLS.contains(&name).then_some(name)
        } else {
            None
        };
        if let Some(name) = name {
            let address = u32::from_str_radix(address, 16)?;
            ensure!(
                (0x2000_0000..0x2000_4ffd).contains(&address),
                "diagnostic symbol lies outside SRAM"
            );
            ensure!(
                result.insert(name.to_owned(), address).is_none(),
                "ambiguous diagnostic symbol {name}"
            );
        }
    }
    for name in ADC_SYMBOLS.iter().chain(SERVICE_SYMBOLS) {
        ensure!(
            result.contains_key(*name),
            "ELF lacks diagnostic symbol {name}"
        );
    }
    Ok(result)
}

fn metrics(log: &str) -> Result<BTreeMap<String, u64>> {
    let mut result = BTreeMap::new();
    for line in log
        .lines()
        .filter_map(|line| line.strip_prefix("INSTRUMENT_METRICS "))
    {
        for field in line.split_whitespace() {
            let (name, value) = field.split_once('=').context("invalid instrument metric")?;
            let value = if let Some(hex) = value.strip_prefix("0x") {
                u64::from_str_radix(hex, 16)?
            } else {
                value.parse()?
            };
            ensure!(
                result.insert(name.to_owned(), value).is_none(),
                "duplicate instrument metric {name}"
            );
        }
    }
    Ok(result)
}

pub fn run(root: &Path, options: &InstrumentArgs) -> Result<()> {
    let llvm = Llvm::discover(root)?;
    let elf = root.join(&options.elf);
    artifacts::elf_layout(&llvm, &elf)?;
    let nm = tooling::output(Command::new(&llvm.nm).args(["-n", "--demangle"]).arg(&elf))?;
    let addresses = symbols(&String::from_utf8(nm.stdout)?)?;
    let definitions = addresses
        .iter()
        .map(|(name, address)| format!("set {name} 0x{address:08x}\n"))
        .collect::<String>();
    let script = definitions
        + &include_str!("../assets/instruments.tcl").replace("{@ELF@}", &tcl_path(&elf)?);
    let directory = root.join(&options.output_dir);
    fs::create_dir_all(&directory)?;
    let script_path = directory.join("instruments.tcl");
    fs::write(&script_path, script)?;
    if options.dry_run {
        println!("Generated {}; no probe was opened", script_path.display());
        return Ok(());
    }
    println!(
        "Testing ST-Link {}; keep every physical button released",
        options.probe
    );
    let output = Command::new("openocd")
        .current_dir(root)
        .args(["-f", "interface/stlink.cfg", "-c"])
        .arg(format!("adapter serial {}", options.probe))
        .args([
            "-c",
            "transport select swd",
            "-f",
            "target/stm32f1x.cfg",
            "-c",
            "adapter speed 100",
            "-c",
            "gdb port disabled",
            "-c",
            "tcl port disabled",
            "-c",
            "telnet port disabled",
            "-f",
        ])
        .arg(&script_path)
        .output()
        .context("start OpenOCD for instrument regression")?;
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    fs::write(directory.join("openocd.log"), &log)?;
    let decoded = metrics(&log);
    let parse_error = decoded.as_ref().err().map(ToString::to_string);
    let metrics = decoded.unwrap_or_default();
    let passed = output.status.success()
        && parse_error.is_none()
        && log
            .lines()
            .any(|line| line == "INSTRUMENT_REGRESSION_COMPLETE")
        && metrics.contains_key("adc_frames")
        && metrics.contains_key("i2c_probes");
    let bus_result = match (
        metrics.get("i2c_errors"),
        metrics.get("i2c_probes"),
        metrics.get("retry_errors"),
        metrics.get("retry_probes"),
    ) {
        (Some(0), Some(112), Some(0), Some(112)) => "completed_address_scan_and_retry",
        (Some(errors), _, Some(retry_errors), _) if *errors > 0 || *retry_errors > 0 => {
            "explicit_bus_error_check_pullups_and_wiring"
        }
        _ => "not_verified",
    };
    let report = serde_json::json!({"passed":passed,"probe_serial":options.probe,
        "elf_sha256":artifacts::hash(&fs::read(&elf)?),"i2c_result":bus_result,
        "metrics":metrics,"metric_parse_error":parse_error});
    fs::write(
        directory.join("results.json"),
        serde_json::to_string_pretty(&report)? + "\n",
    )?;
    ensure!(
        passed,
        "instrument regression failed; inspect {}/openocd.log and results.json",
        directory.display()
    );
    println!(
        "ADC run/hold/resume and navigation passed; I2C: {bus_result}; ACKs={}",
        metrics.get("i2c_acks").copied().unwrap_or(0)
    );
    println!(
        "The regular application is running; results saved in {}",
        directory.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn cli_requires_explicit_safe_serial_and_accepts_dry_run() {
        assert!(crate::Cli::try_parse_from(["xtask", "instruments", "--dry-run"]).is_err());
        assert!(
            crate::Cli::try_parse_from(["xtask", "instruments", "--probe", "probe;shutdown"])
                .is_err()
        );
        assert!(
            crate::Cli::try_parse_from([
                "xtask",
                "instruments",
                "--probe",
                "01380173524300183638414B",
                "--dry-run"
            ])
            .is_ok()
        );
        assert!(serial("").is_err());
        assert!(tcl_path(Path::new("bad}path.elf")).is_err());
    }

    #[test]
    fn symbols_require_correct_module_and_all_diagnostics() {
        let mut output = String::new();
        for (prefix, names) in [
            ("platform::adc", ADC_SYMBOLS),
            ("services", SERVICE_SYMBOLS),
        ] {
            for name in names {
                output +=
                    &format!("20000020 b gamebox_f103_firmware::{prefix}::{name}::h12345 (.0)\n");
            }
        }
        assert_eq!(
            symbols(&output).unwrap().len(),
            ADC_SYMBOLS.len() + SERVICE_SYMBOLS.len()
        );
        assert!(symbols(&output.replace("platform::adc", "other")).is_err());
        assert!(symbols(&output.replace("20000020", "08000020")).is_err());
        assert!(symbols(&(output.clone() + &output)).is_err());
    }

    #[test]
    fn metric_parser_preserves_adc_codes_and_bus_failure() {
        let result = metrics("INSTRUMENT_METRICS adc_min=0x100 adc_max=4095 i2c_errors=1").unwrap();
        assert_eq!(result["adc_min"], 256);
        assert_eq!(result["adc_max"], 4095);
        assert_eq!(result["i2c_errors"], 1);
        assert!(metrics("INSTRUMENT_METRICS adc_min=1 adc_min=2").is_err());
    }
}
