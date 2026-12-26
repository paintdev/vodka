//! Read-only fallback for native Linux. List every DRM card because its index
//! cannot tell us which one Wine selected. Kernel versions are not Mesa versions.
use crate::hardware::Hardware;
use std::{fs, path::Path};

#[cfg(target_os = "linux")]
use super::bus;
// Windows includes this file directly for the DRM fixture tests.
#[cfg(all(windows, test))]
#[path = "bus.rs"]
mod bus;

#[derive(Default)]
pub(super) struct Inventory {
    pub(super) count: usize,
    has_nvidia: bool,
    buses: Vec<bus::Adapter>,
}

impl Inventory {
    pub(super) fn bus_check(&self) -> Option<crate::pcsetup::Check> {
        bus::check(&self.buses)
    }
}

// Generic amdgpu PCI IDs can cover several products. Match the PCI revision
// against the host's libdrm table when sysfs has no marketing name.
fn amd_model(root: &Path, device: &Path, id: &str) -> Option<String> {
    if let Ok(name) = fs::read_to_string(device.join("product_name"))
        && name.contains("RX")
    {
        return Some(name.trim().to_owned());
    }
    let hex = |s: &str| u16::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    let revision = hex(&fs::read_to_string(device.join("revision")).ok()?)?;
    let ids = fs::read_to_string(root.join("usr/share/libdrm/amdgpu.ids")).ok()?;
    ids.lines().find_map(|line| {
        let mut fields = line.splitn(3, ',').map(str::trim);
        if fields.next()?.eq_ignore_ascii_case(id) && hex(fields.next()?)? == revision {
            return Some(fields.next()?.to_owned());
        }
        None
    })
}

/// Whether an AMD DRM device is an integrated GPU / APU based on safe sysfs
/// signals (`mem_info_vram_total <= 2 GiB`, APU codenames, or `boot_vga` +
/// integrated Radeon naming). Discrete Radeon RX cards are never excluded.
const AMD_IGPU_MAX_VRAM: usize = 2 * 1024 * 1024 * 1024;

fn is_amd_apu_name(name: &str, boot_vga: bool) -> bool {
    if crate::hardware::architecture(Some(name)).starts_with("rdna") {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    const APU_CODENAMES: &[&str] = &[
        "granite ridge",
        "raphael",
        "phoenix",
        "rembrandt",
        "cezanne",
        "renoir",
        "strix",
        "hawk point",
        "krackan",
        "vangogh",
        "van gogh",
        "barcelo",
        "lucienne",
        "picasso",
        "raven",
        "mendocino",
        "yellow carp",
        "green sardine",
    ];
    if APU_CODENAMES.iter().any(|hint| lower.contains(hint)) {
        return true;
    }
    let has_discrete_marker = lower.contains("rx ")
        || lower.contains("rx") && lower.split("rx").nth(1).is_some_and(|rest| {
            rest.trim_start().as_bytes().first().is_some_and(u8::is_ascii_digit)
        })
        || lower.contains("pro ")
        || lower.contains("radeon vii")
        || lower.contains("firepro")
        || lower.contains("instinct")
        || lower.contains("fury")
        || lower.contains("nano");
    if has_discrete_marker {
        return false;
    }
    const INTEGRATED_NAMES: &[&str] = &[
        "radeon graphics",
        "radeon(tm) graphics",
        "radeon vega",
        "radeon 610m",
        "radeon 660m",
        "radeon 680m",
        "radeon 740m",
        "radeon 760m",
        "radeon 780m",
        "radeon 840m",
        "radeon 860m",
        "radeon 880m",
        "radeon 890m",
        "radeon 8050s",
        "radeon 8060s",
    ];
    if INTEGRATED_NAMES.iter().any(|hint| lower.contains(hint)) {
        return true;
    }
    boot_vga && lower.contains("radeon")
}

fn amd_is_integrated(device: &Path, vram: Option<usize>, model: Option<&str>) -> bool {
    if vram.is_some_and(|bytes| bytes <= AMD_IGPU_MAX_VRAM) {
        return true;
    }
    let boot_vga = fs::read_to_string(device.join("boot_vga"))
        .ok()
        .is_some_and(|s| s.trim() == "1");
    if model.is_some_and(|name| is_amd_apu_name(name, boot_vga)) {
        return true;
    }
    fs::read_to_string(device.join("product_name"))
        .ok()
        .is_some_and(|name| is_amd_apu_name(name.trim(), boot_vga))
}

/// Whether a card is discrete. NVIDIA never ships an integrated GPU. Intel's
/// iGPU is always PCI device 00:02.0, so Arc cards elsewhere are discrete.
/// AMD iGPUs/APUs are excluded via VRAM carveout (<= 2 GiB) or APU/integrated
/// sysfs hints so hybrid Ryzen + dGPU desktops select the discrete GPU (#5354).
fn is_discrete(
    vendor: u32,
    slot: &str,
    device: &Path,
    vram: Option<usize>,
    model: Option<&str>,
) -> bool {
    if vendor == 0x8086 && slot.ends_with("00:02.0") {
        return false;
    }
    if vendor == 0x1002 && amd_is_integrated(device, vram, model) {
        return false;
    }
    true
}

fn parse_drm_mode(line: &str) -> Option<(u32, u32)> {
    let trimmed = line.trim();
    let (w, h) = trimmed.split_once('x').or_else(|| trimmed.split_once('X'))?;
    let h = h.strip_suffix(['i', 'p', 'I', 'P']).unwrap_or(h);
    let (w, h) = (w.parse::<u32>().ok()?, h.parse::<u32>().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// Scans `/sys/class/drm/card*-*` for a connected display connector and parses
/// the first valid `WxH` mode from its `modes` file, preferring connectors
/// marked `enabled` (#5374).
pub(crate) fn primary_display_in(root: &Path) -> Option<(u32, u32)> {
    let Ok(entries) = fs::read_dir(root.join("sys/class/drm")) else {
        return None;
    };
    let mut connectors: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rest = name.strip_prefix("card")?;
            let (card_num, _) = rest.split_once('-')?;
            card_num.parse::<u32>().ok()?;
            Some((name, entry.path()))
        })
        .collect();
    connectors.sort_by(|a, b| a.0.cmp(&b.0));

    let mut fallback = None;
    for (_, path) in connectors {
        let Ok(status) = fs::read_to_string(path.join("status")) else {
            continue;
        };
        if status.trim() != "connected" {
            continue;
        }
        let Ok(modes) = fs::read_to_string(path.join("modes")) else {
            continue;
        };
        let Some(mode) = modes.lines().find_map(parse_drm_mode) else {
            continue;
        };
        let enabled = fs::read_to_string(path.join("enabled"))
            .ok()
            .is_some_and(|s| s.trim() == "enabled");
        if enabled {
            return Some(mode);
        }
        fallback.get_or_insert(mode);
    }
    fallback
}

#[cfg(target_os = "linux")]
pub(crate) fn primary_display() -> Option<(u32, u32)> {
    primary_display_in(Path::new("/"))
}

struct Card {
    label: String,
    model: Option<String>,
    driver: String,
    vendor: u32,
    vram: Option<usize>,
    discrete: bool,
}

#[cfg(any(test, target_os = "linux"))]
fn describe(hardware: &mut Hardware, root: &Path, nvidia: &str) -> Inventory {
    describe_with_filter(hardware, root, nvidia, None)
}

fn describe_with_filter(
    hardware: &mut Hardware,
    root: &Path,
    nvidia: &str,
    device_filter: Option<&str>,
) -> Inventory {
    let mut inventory = Inventory::default();
    if let Ok(os) = fs::read_to_string(root.join("etc/os-release"))
        && let Some(name) = os
            .lines()
            .find_map(|line| line.strip_prefix("PRETTY_NAME="))
    {
        hardware.os = name.trim_matches('"').to_owned();
    }
    (hardware.display_width, hardware.display_height) = primary_display_in(root).unzip();
    let Ok(entries) = fs::read_dir(root.join("sys/class/drm")) else {
        return inventory;
    };
    let mut cards = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name
            .strip_prefix("card")
            .is_some_and(|s| s.parse::<u32>().is_ok())
        {
            continue;
        }
        let device = entry.path().join("device");
        let Ok(info) = fs::read_to_string(device.join("uevent")) else {
            continue;
        };
        let field = |key: &str| info.lines().find_map(|line| line.strip_prefix(key));
        let Some(pci) = field("PCI_ID=") else {
            continue;
        };
        let Some((vendor, id)) = pci.split_once(':') else {
            continue;
        };
        if ![vendor, id]
            .iter()
            .all(|v| v.len() == 4 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            continue;
        }
        let Ok(vendor) = u32::from_str_radix(vendor, 16) else {
            continue;
        };
        inventory.has_nvidia |= vendor == 0x10de;
        let driver = field("DRIVER=").unwrap_or("unknown");
        let version = fs::read_to_string(device.join("driver/module/version")).unwrap_or_default();
        let slot = field("PCI_SLOT_NAME=").unwrap_or_default();
        let gpu = nvidia.lines().find_map(|line| {
            let mut fields = line.split(',').map(str::trim);
            let address = fields.next()?;
            if vendor != 0x10de
                || slot.is_empty()
                || !address
                    .trim_start_matches('0')
                    .eq_ignore_ascii_case(slot.trim_start_matches('0'))
            {
                return None;
            }
            Some((
                fields.next()?,
                fields
                    .next()?
                    .parse::<usize>()
                    .ok()?
                    .checked_mul(1024 * 1024)?,
            ))
        });
        let vram = gpu
            .map(|(_, v)| v)
            .or_else(|| {
                fs::read_to_string(device.join("mem_info_vram_total"))
                    .ok()?
                    .trim()
                    .parse()
                    .ok()
            })
            .filter(|v| *v > 0);
        let amd = if vendor == 0x1002 {
            amd_model(root, &device, id)
        } else {
            None
        };
        let model = gpu.map(|(name, _)| name).or(amd.as_deref());
        inventory
            .buses
            .extend(bus::adapter(&device, vendor, model, vram, &name));
        // Keep the additional model lookup local to Health. The shared GPU
        // label also drives architecture-dependent launch settings.
        let label = gpu.map_or_else(
            || format!("{name} PCI {pci}"),
            |(label, _)| format!("{name} {label}"),
        );
        let discrete = is_discrete(vendor, slot, &device, vram, model);
        cards.push(Card {
            label,
            model: model.map(str::to_owned),
            driver: format!("{name} kernel {driver} {}", version.trim())
                .trim_end()
                .to_owned(),
            vendor,
            vram,
            discrete,
        });
    }
    cards.sort_by(|a, b| a.label.cmp(&b.label));
    inventory.count = cards.len();
    // Pick the only card, the only discrete card, or among 2+ genuine discrete
    // cards honor VKD3D_FILTER_DEVICE_NAME / DXVK_FILTER_DEVICE_NAME and
    // otherwise choose the discrete card with highest reported VRAM (#5354).
    let discrete: Vec<&Card> = cards.iter().filter(|c| c.discrete).collect();
    let needle = device_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let selected = match (cards.as_slice(), discrete.as_slice()) {
        ([only], _) => Some(only),
        (_, [one]) => Some(*one),
        (_, multi) if multi.len() >= 2 => needle
            .as_deref()
            .and_then(|f| {
                multi.iter().copied().find(|card| {
                    card.model
                        .as_deref()
                        .is_some_and(|m| m.to_ascii_lowercase().contains(f))
                        || card.label.to_ascii_lowercase().contains(f)
                })
            })
            .or_else(|| {
                let mut best = multi[0];
                for &card in &multi[1..] {
                    if card.vram.unwrap_or(0) > best.vram.unwrap_or(0) {
                        best = card;
                    }
                }
                Some(best)
            }),
        _ => None,
    };
    if let Some(card) = selected {
        hardware.arch = crate::hardware::architecture(Some(&card.label));
        hardware.vendor_id = Some(card.vendor);
        hardware.vram_bytes = card.vram;
    }
    if !cards.is_empty() {
        let (gpus, drivers): (Vec<_>, Vec<_>) =
            cards.into_iter().map(|c| (c.label, c.driver)).unzip();
        hardware.gpu = Some(gpus.join(", "));
        hardware.driver = Some(drivers.join(", "));
    }
    inventory
}

fn empty_hardware() -> Hardware {
    Hardware {
        arch: "unknown".into(),
        gpu: None,
        vendor_id: None,
        vram_bytes: None,
        display_width: None,
        display_height: None,
        logical_cores: std::thread::available_parallelism().map_or(1, usize::from),
        os: std::env::consts::OS.to_owned(),
        driver: None,
        driver_version: None,
        memory_modules: vec![],
        additional_adapters: vec![],
    }
}

#[test]
fn linux_facts_skip_connectors_and_exclude_unrelated_device_fields() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut hw = empty_hardware();
    describe(&mut hw, root, "");
    assert!(hw.gpu.is_none());
    fs::create_dir(root.join("etc")).unwrap();
    fs::write(root.join("etc/os-release"), "PRETTY_NAME=\"Test Linux\"\n").unwrap();
    for name in ["card0", "card1", "card0-HDMI-A-1"] {
        let device = root.join("sys/class/drm").join(name).join("device");
        fs::create_dir_all(device.join("driver/module")).unwrap();
        fs::write(
            device.join("uevent"),
            "DRIVER=test\nPCI_ID=1002:1234\nSERIAL=private\n",
        )
        .unwrap();
        fs::write(device.join("driver/module/version"), "1.2.3\n").unwrap();
    }
    describe(&mut hw, root, "");
    assert_eq!(hw.os, "Test Linux");
    assert_eq!(hw.gpu.unwrap(), "card0 PCI 1002:1234, card1 PCI 1002:1234");
    assert_eq!(
        hw.driver.unwrap(),
        "card0 kernel test 1.2.3, card1 kernel test 1.2.3"
    );
}

#[cfg(target_os = "linux")]
fn device_filter_from_env() -> Option<String> {
    ["VKD3D_FILTER_DEVICE_NAME", "DXVK_FILTER_DEVICE_NAME"]
        .into_iter()
        .find_map(|key| {
            let value = std::env::var(key).ok()?;
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
}

#[cfg(target_os = "linux")]
fn probe() -> (Hardware, Inventory) {
    let mut hardware = empty_hardware();
    let root = Path::new("/");
    let filter = device_filter_from_env();
    let mut inventory = describe_with_filter(&mut hardware, root, "", filter.as_deref());
    if inventory.has_nvidia {
        let mut cmd = std::process::Command::new("/usr/bin/nvidia-smi");
        cmd.args([
            "--query-gpu=pci.bus_id,name,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(750);
            while matches!(child.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = child.kill();
            }
            if let Ok(out) = child.wait_with_output()
                && out.status.success()
            {
                inventory = describe_with_filter(
                    &mut hardware,
                    root,
                    &String::from_utf8_lossy(&out.stdout),
                    filter.as_deref(),
                );
            }
        }
    }
    if let Ok(kernel) = fs::read_to_string("/proc/sys/kernel/osrelease") {
        hardware
            .os
            .push_str(&format!(" (kernel {})", kernel.trim()));
    }
    (hardware, inventory)
}

#[cfg(target_os = "linux")]
pub(super) fn cached() -> &'static (Hardware, Inventory) {
    static CACHE: std::sync::OnceLock<(Hardware, Inventory)> = std::sync::OnceLock::new();
    CACHE.get_or_init(probe)
}
#[cfg(target_os = "linux")]
pub fn detect() -> Hardware {
    cached().0.clone()
}

#[test]
fn vram_is_correlated_by_pci_address() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path().join("sys/class/drm/card1/device");
    fs::create_dir_all(&d).unwrap();
    fs::write(
        d.join("uevent"),
        "PCI_ID=10DE:1234\nPCI_SLOT_NAME=0000:04:00.0\n",
    )
    .unwrap();
    let mut h = empty_hardware();
    assert_eq!(
        describe(
            &mut h,
            t.path(),
            "00000000:01:00.0, Other, 1024\n00000000:04:00.0, Card, 4096"
        )
        .count,
        1
    );
    assert_eq!(h.vram_bytes, Some(4096 * 1024 * 1024));
    assert!(h.gpu.unwrap().contains("Card"));
}

#[test]
fn mixed_cards_keep_bus_reports_separate_and_guest_unselected() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let amd = root.join("sys/class/drm/card1/device");
    let nv = root.join("sys/class/drm/card0/device");
    let drm = root.join("usr/share/libdrm");
    for d in [&amd, &nv, &drm] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(amd.join("uevent"), "PCI_ID=1002:73BF\n").unwrap();
    fs::write(amd.join("revision"), "0xc3\n").unwrap();
    fs::write(
        drm.join("amdgpu.ids"),
        "# test\n73BF, C2, Other\n73BF,\tC3,\tAMD Radeon RX 6800\n",
    )
    .unwrap();
    fs::write(amd.join("mem_info_vram_total"), "17179869184").unwrap();
    fs::write(amd.join("resource"), "0x100000000 0x10fffffff 0x14220c\n").unwrap();
    let mut single = empty_hardware();
    assert!(describe(&mut single, root, "").bus_check().is_some());
    assert_eq!(single.gpu.as_deref(), Some("card1 PCI 1002:73BF"));
    assert_eq!(single.arch, "unknown");
    fs::write(
        nv.join("uevent"),
        "PCI_ID=10DE:1234\nPCI_SLOT_NAME=0000:04:00.0\n",
    )
    .unwrap();
    fs::write(nv.join("current_link_width"), "8").unwrap();
    fs::write(nv.join("max_link_width"), "8").unwrap();
    let mut hw = empty_hardware();
    assert!(describe(&mut hw, root, "").has_nvidia);
    let inventory = describe(
        &mut hw,
        root,
        "00000000:04:00.0, NVIDIA GeForce RTX 3070, 8192",
    );
    let check = inventory.bus_check().unwrap();
    assert_eq!(inventory.count, 2);
    assert_eq!(check.status, crate::pcsetup::Status::Warn);
    assert!(
        check.detail.contains(
            "card0 NVIDIA GeForce RTX 3070: PCIe x8 (max x8), CPU-visible VRAM BAR unknown"
        )
    );
    assert!(check.detail.contains(
        "card1 AMD Radeon RX 6800: PCIe unknown (max unknown), CPU-visible VRAM BAR 256 MiB"
    ));
    assert!(check.detail.contains("Guest selection unverified"));
    // Both discrete GPUs are genuine: highest reported VRAM wins by default (16 GiB RX 6800 > 8 GiB RTX 3070).
    assert_eq!(hw.vendor_id, Some(0x1002));
    assert_eq!(hw.vram_bytes, Some(17179869184));
    // Explicit device filter overrides VRAM ranking (#5354).
    let mut filtered = empty_hardware();
    describe_with_filter(
        &mut filtered,
        root,
        "00000000:04:00.0, NVIDIA GeForce RTX 3070, 8192",
        Some("RTX 3070"),
    );
    assert_eq!(filtered.vendor_id, Some(0x10de));
    assert_eq!(filtered.arch, "ampere");
    assert_eq!(filtered.vram_bytes, Some(8192 * 1024 * 1024));
}

#[test]
fn the_only_discrete_card_is_selected_beside_an_igpu() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    for (card, uevent) in [
        ("card1", "PCI_ID=8086:4680\nPCI_SLOT_NAME=0000:00:02.0\n"),
        ("card2", "PCI_ID=10DE:2216\nPCI_SLOT_NAME=0000:01:00.0\n"),
    ] {
        let d = root.join("sys/class/drm").join(card).join("device");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("uevent"), uevent).unwrap();
    }
    let mut hw = empty_hardware();
    describe(&mut hw, root, "00000000:01:00.0, NVIDIA GeForce RTX 3080, 10240");
    assert_eq!(hw.vendor_id, Some(0x10de));
    assert_eq!(hw.arch, "ampere");
    assert_eq!(hw.vram_bytes, Some(10240 * 1024 * 1024));
    // A second NVIDIA card selects the higher-VRAM discrete card instead of returning None (#5354).
    let d = root.join("sys/class/drm/card3/device");
    fs::create_dir_all(&d).unwrap();
    fs::write(d.join("uevent"), "PCI_ID=10DE:2684\nPCI_SLOT_NAME=0000:02:00.0\n").unwrap();
    let mut hw = empty_hardware();
    describe(
        &mut hw,
        root,
        "00000000:01:00.0, NVIDIA GeForce RTX 3080, 10240\n00000000:02:00.0, NVIDIA GeForce RTX 4090, 24576",
    );
    assert_eq!(hw.vendor_id, Some(0x10de));
    assert_eq!(hw.arch, "ada");
    assert_eq!(hw.vram_bytes, Some(24576 * 1024 * 1024));
}

#[test]
fn amd_apu_is_excluded_beside_discrete_gpu_and_dual_dgpus_pick_best() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let apu = root.join("sys/class/drm/card0/device");
    let nv = root.join("sys/class/drm/card1/device");
    fs::create_dir_all(&apu).unwrap();
    fs::create_dir_all(&nv).unwrap();
    fs::write(apu.join("uevent"), "PCI_ID=1002:164E\nPCI_SLOT_NAME=0000:10:00.0\n").unwrap();
    fs::write(apu.join("mem_info_vram_total"), "536870912").unwrap(); // 512 MiB UMA carveout
    fs::write(nv.join("uevent"), "PCI_ID=10DE:2704\nPCI_SLOT_NAME=0000:01:00.0\n").unwrap();

    let mut hw = empty_hardware();
    describe(&mut hw, root, "00000000:01:00.0, NVIDIA GeForce RTX 4080, 16384");
    assert_eq!(hw.vendor_id, Some(0x10de));
    assert_eq!(hw.arch, "ada");
    assert_eq!(hw.vram_bytes, Some(16384 * 1024 * 1024));

    // Even with a 4 GiB UMA carveout, Ryzen APU name hints + boot_vga exclude the iGPU.
    fs::write(apu.join("mem_info_vram_total"), "4294967296").unwrap();
    fs::write(apu.join("boot_vga"), "1\n").unwrap();
    for apu_name in [
        "AMD Radeon(TM) Graphics (Raphael)",
        "AMD Radeon Graphics (Granite Ridge)",
        "AMD Radeon 780M (Phoenix)",
        "AMD Radeon 680M (Rembrandt)",
        "AMD Radeon Graphics (Cezanne)",
        "AMD Radeon Graphics (Renoir)",
        "AMD Radeon 890M (Strix Point)",
    ] {
        fs::write(apu.join("product_name"), format!("{apu_name}\n")).unwrap();
        let mut hw = empty_hardware();
        describe(&mut hw, root, "00000000:01:00.0, NVIDIA GeForce RTX 4080, 16384");
        assert_eq!(hw.vendor_id, Some(0x10de), "{apu_name}");
        assert_eq!(hw.arch, "ada", "{apu_name}");
    }

    // An AMD APU as the sole card in the system is still selected.
    fs::remove_dir_all(root.join("sys/class/drm/card1")).unwrap();
    let mut solo = empty_hardware();
    describe(&mut solo, root, "");
    assert_eq!(solo.vendor_id, Some(0x1002));
}

#[test]
fn selection_across_igpu_and_dgpu_combinations() {
    const IGPU: &str = "8086:4680 0000:00:02.0";
    const ARC: &str = "8086:56A0 0000:03:00.0";
    const AMD: &str = "1002:73BF 0000:04:00.0";
    const NV: &str = "10DE:2216 0000:01:00.0";
    const NV2: &str = "10DE:2504 0000:02:00.0";
    for (cards, want) in [
        (&[IGPU][..], Some(0x8086)),
        (&[IGPU, NV], Some(0x10de)),
        (&[IGPU, AMD], Some(0x1002)),
        (&[IGPU, ARC], Some(0x8086)),
        // 2+ discrete cards pick deterministically (first discrete when VRAM is unknown).
        (&[IGPU, ARC, NV], Some(0x8086)),
        (&[AMD, NV], Some(0x1002)),
        (&[NV, NV2], Some(0x10de)),
        (&[IGPU, NV, NV2], Some(0x10de)),
    ] {
        let t = tempfile::tempdir().unwrap();
        for (i, card) in cards.iter().enumerate() {
            let (id, slot) = card.split_once(' ').unwrap();
            let d = t.path().join(format!("sys/class/drm/card{i}/device"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("uevent"), format!("PCI_ID={id}\nPCI_SLOT_NAME={slot}\n")).unwrap();
        }
        let mut hw = empty_hardware();
        describe(&mut hw, t.path(), "");
        assert_eq!(hw.vendor_id, want, "{cards:?}");
    }
}

#[test]
fn primary_display_reads_connected_drm_connectors_and_prefers_enabled() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let drm = root.join("sys/class/drm");
    fs::create_dir_all(&drm).unwrap();
    assert_eq!(primary_display_in(root), None);

    // Disconnected connector is ignored.
    let disc = drm.join("card0-HDMI-A-1");
    fs::create_dir_all(&disc).unwrap();
    fs::write(disc.join("status"), "disconnected\n").unwrap();
    fs::write(disc.join("enabled"), "disabled\n").unwrap();
    fs::write(disc.join("modes"), "3840x2160\n").unwrap();
    assert_eq!(primary_display_in(root), None);

    // Connected but not enabled connector is used as fallback (and interlaced/invalid modes handled).
    let conn_disabled = drm.join("card0-DP-1");
    fs::create_dir_all(&conn_disabled).unwrap();
    fs::write(conn_disabled.join("status"), "connected\n").unwrap();
    fs::write(conn_disabled.join("enabled"), "disabled\n").unwrap();
    fs::write(conn_disabled.join("modes"), "invalid\n1920x1080i\n1280x720\n").unwrap();
    assert_eq!(primary_display_in(root), Some((1920, 1080)));

    // Enabled connected connector takes precedence (including ultrawide modes).
    let conn_enabled = drm.join("card1-DP-2");
    fs::create_dir_all(&conn_enabled).unwrap();
    fs::write(conn_enabled.join("status"), "connected\n").unwrap();
    fs::write(conn_enabled.join("enabled"), "enabled\n").unwrap();
    fs::write(conn_enabled.join("modes"), "3440x1440\n2560x1440\n").unwrap();
    assert_eq!(primary_display_in(root), Some((3440, 1440)));

    // describe() populates display_width and display_height from DRM connectors.
    let mut hw = empty_hardware();
    describe(&mut hw, root, "");
    assert_eq!((hw.display_width, hw.display_height), (Some(3440), Some(1440)));
}
