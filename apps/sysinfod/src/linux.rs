//! Direct Linux sysfs/procfs/statvfs telemetry probes.

use serde_json::{Map, Value, json};
use std::{env, fs, mem::MaybeUninit, path::Path};

pub fn read_trimmed(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

pub fn field(input: &str, delimiter: char, key: &str) -> String {
    input
        .lines()
        .filter_map(|line| line.split_once(delimiter))
        .find(|(name, _)| name.trim() == key)
        .map(|(_, value)| value.trim().trim_matches('"').to_owned())
        .unwrap_or_default()
}

fn number<T: std::str::FromStr>(value: &str) -> Option<T> {
    value.split_whitespace().next()?.parse().ok()
}

pub fn entries(path: impl AsRef<Path>) -> Vec<std::path::PathBuf> {
    let mut items: Vec<_> = fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    items.sort();
    items
}

pub fn parse_os_release(release: &str, kernel: &str) -> Map<String, Value> {
    let mut map = Map::new();
    for (k, v) in [
        ("name", field(release, '=', "NAME")),
        ("distribution", field(release, '=', "PRETTY_NAME")),
        ("version", field(release, '=', "VERSION_ID")),
        ("kernel", kernel.to_owned()),
        ("architecture", env::consts::ARCH.to_owned()),
    ] {
        if !v.is_empty() {
            map.insert(k.into(), json!(v));
        }
    }
    map
}

pub fn os() -> Map<String, Value> {
    let release = read_trimmed("/etc/os-release");
    let kernel = read_trimmed("/proc/sys/kernel/osrelease");
    parse_os_release(&release, &kernel)
}

pub fn hardware() -> Map<String, Value> {
    let cpuinfo = read_trimmed("/proc/cpuinfo");
    let processors = cpuinfo
        .lines()
        .filter(|line| {
            line.split_once(':')
                .is_some_and(|(name, _)| name.trim() == "processor")
        })
        .count();
    let mut map = Map::new();
    for (k, v) in [
        ("model", read_trimmed("/sys/class/dmi/id/product_name")),
        ("vendor", read_trimmed("/sys/class/dmi/id/sys_vendor")),
        ("firmware", read_trimmed("/sys/class/dmi/id/bios_version")),
        ("processor", field(&cpuinfo, ':', "model name")),
    ] {
        if !v.is_empty() {
            map.insert(k.into(), json!(v));
        }
    }
    if processors > 0 {
        map.insert("logicalProcessors".into(), json!(processors as u32));
    }
    map.insert("uefi".into(), json!(Path::new("/sys/firmware/efi").is_dir()));
    map.insert(
        "cgroupV2".into(),
        json!(Path::new("/sys/fs/cgroup/cgroup.controllers").exists()),
    );
    map
}

pub fn gpus() -> Vec<Value> {
    entries("/sys/class/drm")
        .into_iter()
        .filter_map(|card| {
            let name = card.file_name()?.to_str()?;
            if !name.strip_prefix("card").is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
            }) {
                return None;
            }
            let device = card.join("device");
            let driver = fs::read_link(device.join("driver"))
                .ok()
                .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
                .unwrap_or_default();
            Some(json!({
                "name": name,
                "vendorId": read_trimmed(device.join("vendor")),
                "deviceId": read_trimmed(device.join("device")),
                "driver": driver,
            }))
        })
        .collect()
}

fn disk_space() -> Option<(u64, u64)> {
    let mut info = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: statvfs initializes `info` on success and `c"/"` is NUL-terminated.
    unsafe {
        if libc::statvfs(c"/".as_ptr(), info.as_mut_ptr()) != 0 {
            return None;
        }
        let info = info.assume_init();
        Some((
            info.f_blocks.saturating_mul(info.f_frsize),
            info.f_bavail.saturating_mul(info.f_frsize),
        ))
    }
}

pub fn parse_root_filesystem(mountinfo: &str) -> Option<String> {
    for line in mountinfo.lines() {
        if let Some((mount, fs_type)) = line.split_once(" - ")
            && mount.split_whitespace().nth(4) == Some("/")
            && let Some(fs_type) = fs_type.split_whitespace().next()
        {
            return Some(fs_type.to_owned());
        }
    }
    None
}

pub fn filesystems() -> Map<String, Value> {
    let mut map = Map::new();
    if let Some((total, free)) = disk_space() {
        map.insert("diskTotal".into(), json!(total));
        map.insert("diskFree".into(), json!(free));
    }
    if let Some(fs_type) = parse_root_filesystem(&read_trimmed("/proc/self/mountinfo")) {
        map.insert("rootFilesystem".into(), json!(fs_type));
    }
    map
}

pub fn parse_meminfo(meminfo: &str) -> Map<String, Value> {
    let mut map = Map::new();
    let bytes = |key| number::<u64>(&field(meminfo, ':', key)).and_then(|kb| kb.checked_mul(1024));
    for (id, key) in [
        ("memoryTotal", "MemTotal"),
        ("memoryAvailable", "MemAvailable"),
        ("swapTotal", "SwapTotal"),
        ("swapFree", "SwapFree"),
    ] {
        if let Some(value) = bytes(key) {
            map.insert(id.into(), json!(value));
        }
    }
    if let (Some(total), Some(available)) = (
        map.get("memoryTotal").and_then(Value::as_u64),
        map.get("memoryAvailable").and_then(Value::as_u64),
    ) {
        map.insert("memoryUsed".into(), json!(total.saturating_sub(available)));
    }
    map
}

pub fn memory() -> Map<String, Value> {
    parse_meminfo(&read_trimmed("/proc/meminfo"))
}

pub fn parse_cpu_ticks(stat: &str) -> Option<(u64, u64)> {
    let cpu = stat.lines().next()?.strip_prefix("cpu ")?;
    let ticks = cpu
        .split_whitespace()
        .take(8)
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let [user, nice, system, idle, wait, irq, soft_irq, steal] = ticks.as_slice() else {
        return None;
    };
    Some((
        user + nice + system + idle + wait + irq + soft_irq + steal,
        idle + wait,
    ))
}

pub fn cpu_ticks() -> Option<(u64, u64)> {
    parse_cpu_ticks(&read_trimmed("/proc/stat"))
}

pub fn gpu_usage_percent() -> Option<f64> {
    for card in entries("/sys/class/drm") {
        let Some(name) = card.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name
            .strip_prefix("card")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let raw = read_trimmed(card.join("device/gpu_busy_percent"));
        if let Some(value) = number::<f64>(&raw) {
            return Some(value.clamp(0.0, 100.0));
        }
    }
    if !Path::new("/sys/module/nvidia").exists() {
        return None;
    }
    type NvidiaCache = std::sync::Mutex<Option<(std::time::Instant, Option<f64>)>>;
    static NVIDIA_CACHE: std::sync::OnceLock<NvidiaCache> = std::sync::OnceLock::new();
    let cache = NVIDIA_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((ts, val)) = *guard
        && ts.elapsed() < std::time::Duration::from_millis(900)
    {
        return val;
    }
    let val = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=utilization.gpu",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| text.lines().next()?.trim().parse::<f64>().ok())
        .map(|v| v.clamp(0.0, 100.0));
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((std::time::Instant::now(), val));
    }
    val
}

pub fn pressure() -> Map<String, Value> {
    let mut map = Map::new();
    for (resource, name) in [
        ("cpu", "cpuPressure"),
        ("memory", "memoryPressure"),
        ("io", "ioPressure"),
    ] {
        if let Some(avg10) = read_trimmed(format!("/proc/pressure/{resource}"))
            .lines()
            .next()
            .and_then(|line| {
                line.split_whitespace()
                    .find_map(|field| field.strip_prefix("avg10="))
            })
            .and_then(number::<f64>)
        {
            map.insert(name.into(), json!(avg10));
        }
    }
    map
}

pub fn metrics() -> Map<String, Value> {
    let mut map = memory();
    if let Some(uptime) = number::<f64>(&read_trimmed("/proc/uptime")) {
        map.insert("uptime".into(), json!(uptime.max(0.0) as u64));
    }
    if let Some(load) = number::<f64>(&read_trimmed("/proc/loadavg")) {
        map.insert("loadAverage1m".into(), json!(load));
    }
    if let Some((total, idle)) = cpu_ticks() {
        map.insert("cpuTotal".into(), json!(total));
        map.insert("cpuIdle".into(), json!(idle));
    }
    if let Some(gpu) = gpu_usage_percent() {
        map.insert("gpuUsagePercent".into(), json!(gpu));
    }
    map.extend(pressure());
    map
}

pub fn temperatures() -> Vec<Value> {
    let mut sensors = Vec::new();
    for chip in entries("/sys/class/hwmon") {
        let name = read_trimmed(chip.join("name"));
        for file in entries(&chip) {
            let Some(channel) = file
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix("_input"))
            else {
                continue;
            };
            if !channel.starts_with("temp") {
                continue;
            }
            let Ok(millidegrees) = read_trimmed(&file).parse::<i64>() else {
                continue;
            };
            let label = read_trimmed(chip.join(format!("{channel}_label")));
            sensors.push(json!({
                "chip": name,
                "label": if label.is_empty() { channel.to_owned() } else { label },
                "celsius": millidegrees as f64 / 1000.0,
            }));
        }
    }
    sensors
}

pub fn usb_devices() -> Vec<Value> {
    entries("/sys/bus/usb/devices")
        .into_iter()
        .filter_map(|device| {
            let vendor = read_trimmed(device.join("idVendor"));
            let product_id = read_trimmed(device.join("idProduct"));
            if vendor.is_empty() || product_id.is_empty() {
                return None;
            }
            let product = read_trimmed(device.join("product"));
            let manufacturer = read_trimmed(device.join("manufacturer"));
            Some(json!({
                "name": if product.is_empty() { format!("{vendor}:{product_id}") } else { product },
                "manufacturer": manufacturer,
                "vendorId": vendor,
                "productId": product_id,
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_os_release_and_mountinfo() {
        let os = parse_os_release(
            "NAME=\"NyxOS\"\nPRETTY_NAME=\"NyxOS 26.05\"\nVERSION_ID=\"26.05\"\n",
            "6.14.0",
        );
        assert_eq!(os["name"], "NyxOS");
        assert_eq!(os["version"], "26.05");
        assert_eq!(os["kernel"], "6.14.0");

        let mountinfo = "24 1 0:22 / / rw,relatime - btrfs /dev/nvme0n1p2 rw,compress=zstd\n";
        assert_eq!(parse_root_filesystem(mountinfo).as_deref(), Some("btrfs"));
    }

    #[test]
    fn parses_meminfo_and_cpu_ticks() {
        let mem = parse_meminfo("MemTotal:       16384000 kB\nMemAvailable:    8192000 kB\n");
        assert_eq!(mem["memoryTotal"], 16_384_000_u64 * 1024);
        assert_eq!(mem["memoryUsed"], 8_192_000_u64 * 1024);

        let stat = "cpu  100 20 30 400 50 5 5 0 0 0\n";
        assert_eq!(parse_cpu_ticks(stat), Some((610, 450)));
    }
}
