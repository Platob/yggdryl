//! Host 3-tier memory & storage topology (`DeviceTopology`, `PhysicalStore`, `TransferLink`)
//! modelling Device VRAM, Host RAM, Volume SSD, and Unified Memory pools with 64-bit nanosecond samples.

use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
#[cfg(not(target_arch = "wasm32"))]
use sysinfo::{DiskKind, Disks};

use crate::hardware::probe::injected_host_disk;
use crate::hardware::{
    AcceleratorKind, BaseHardwareProbe, ComputeTier, HardwareProfile, SystemProbe,
};
use crate::iceberg::monotonic_now_ns;

/// Physical storage tier participating in Yggdryl 3-tier weight & KV placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhysicalStoreKind {
    /// Accelerator device memory (discrete GPU VRAM or Apple Silicon wired unified GPU grant).
    DeviceVram,
    /// System DRAM accessible to CPU and DMA transfers.
    HostRam,
    /// Non-volatile local volume (NVMe / SATA SSD) used for zero-copy `mmap` expert streaming.
    VolumeSsd,
}

impl fmt::Display for PhysicalStoreKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeviceVram => write!(f, "device_vram"),
            Self::HostRam => write!(f, "host_ram"),
            Self::VolumeSsd => write!(f, "volume_ssd"),
        }
    }
}

/// Point-in-time capacity and bandwidth telemetry sample stamped with a 64-bit nanosecond clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreSample {
    /// Monotonic/UTC 64-bit nanosecond sample timestamp.
    pub timestamp_ns: i64,
    /// Total physical capacity of the store in bytes.
    pub total_bytes: u64,
    /// Currently available capacity in bytes.
    pub available_bytes: u64,
    /// Effective sequential/streaming read bandwidth in bytes/sec.
    pub bandwidth_bytes_per_sec: u64,
    /// `true` when `DeviceVram` and `HostRam` share the same underlying physical DRAM pool.
    pub is_unified_memory: bool,
}

/// Discovered or synthetic physical memory/storage tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalStore {
    /// Stable store identifier (e.g. `"vram0"`, `"ram0"`, `"ssd0"`).
    pub id: String,
    /// Tier classification (`DeviceVram`, `HostRam`, `VolumeSsd`).
    pub kind: PhysicalStoreKind,
    /// Human-readable device or volume label.
    pub name: String,
    /// Mount point or device bus identifier.
    pub mount_or_device: String,
    /// Latest capacity & bandwidth sample.
    pub sample: StoreSample,
}

/// Directed interconnect link between two `PhysicalStore`s (e.g. NVMe -> HostRam, PCIe HostRam -> DeviceVram).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferLink {
    /// Source store ID.
    pub from_store_id: String,
    /// Destination store ID.
    pub to_store_id: String,
    /// Sustained transfer bandwidth in bytes/sec.
    pub bandwidth_bytes_per_sec: u64,
    /// Approximate transfer setup latency in nanoseconds.
    pub latency_ns: i64,
    /// `true` when source and destination share physical pages without DMA copies (unified memory).
    pub zero_copy_shared: bool,
}

#[cfg(not(target_arch = "wasm32"))]
static CACHED_PRIMARY_DISK: OnceLock<(String, String, u64, u64, u64)> = OnceLock::new();

fn sample_primary_disk(refresh_live: bool) -> (String, String, u64, u64, u64) {
    if let Some(injected) = injected_host_disk() {
        return injected;
    }

    const GBPS: u64 = 1_000_000_000;
    const GIB: u64 = 1024 * 1024 * 1024;

    #[cfg(not(target_arch = "wasm32"))]
    {
        let probe_fn = || {
            let disks = Disks::new_with_refreshed_list();
            let best = disks
                .list()
                .iter()
                .max_by_key(|d| {
                    let ssd_bonus = match d.kind() {
                        DiskKind::SSD => 1_000 * GIB,
                        _ => 0,
                    };
                    d.available_space().saturating_add(ssd_bonus)
                });

            if let Some(d) = best {
                let name = {
                    let raw = d.name().to_string_lossy().trim().to_string();
                    if raw.is_empty() {
                        "Primary Volume".to_string()
                    } else {
                        raw
                    }
                };
                let mount = d.mount_point().to_string_lossy().to_string();
                let bw = match d.kind() {
                    DiskKind::SSD => 4_500_000_000, // ~4.5 GB/s NVMe PCIe 4.0 baseline
                    DiskKind::HDD => 180_000_000,   // ~180 MB/s spinning disk
                    _ => 2_500_000_000,             // unknown modern OS volume -> conservative SSD
                };
                (
                    name,
                    mount,
                    d.total_space().max(16 * GIB),
                    d.available_space().max(GIB),
                    bw,
                )
            } else {
                (
                    "Local SSD".to_string(),
                    "/".to_string(),
                    256 * GIB,
                    64 * GIB,
                    3 * GBPS,
                )
            }
        };

        if refresh_live {
            probe_fn()
        } else {
            CACHED_PRIMARY_DISK.get_or_init(probe_fn).clone()
        }
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = refresh_live;
        (
            "Host NVMe SSD".to_string(),
            "/".to_string(),
            512 * GIB,
            256 * GIB,
            (9 * GBPS) / 2,
        )
    }
}

/// Complete 3-tier hardware topology graph combining `HardwareProfile`, physical memory/SSD stores,
/// and interconnect transfer links.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTopology {
    /// Base host CPU/RAM/GPU hardware profile.
    pub profile: HardwareProfile,
    /// Discovered physical stores (`DeviceVram` when present, `HostRam`, `VolumeSsd`).
    pub stores: Vec<PhysicalStore>,
    /// Directed interconnect links across stores.
    pub links: Vec<TransferLink>,
    /// Monotonic 64-bit nanosecond topology snapshot timestamp.
    pub sampled_at_ns: i64,
    /// `true` when `DeviceVram` and `HostRam` share unified physical memory (e.g. Apple Silicon).
    pub is_unified_memory: bool,
}

impl DeviceTopology {
    /// Discovers live host 3-tier topology (`DeviceVram`, `HostRam`, `VolumeSsd`) via `SystemProbe` and `sysinfo::Disks`.
    pub fn discover() -> Self {
        let probe = SystemProbe::new();
        Self::from_probe(&probe)
    }

    /// Ultra-fast topology snapshot using `SystemProbe::probe_fast()` and cached primary disk geometry.
    pub fn discover_fast() -> Self {
        let profile = SystemProbe::probe_fast();
        Self::from_profile_and_disk(profile, sample_primary_disk(false))
    }

    /// Builds a `DeviceTopology` from any `BaseHardwareProbe` plus live disk inspection.
    pub fn from_probe(probe: &dyn BaseHardwareProbe) -> Self {
        let profile = probe.probe();
        Self::from_profile_and_disk(profile, sample_primary_disk(true))
    }

    /// Builds a `DeviceTopology` from an explicit `HardwareProfile` and `(name, mount, total_bytes, available_bytes, bandwidth_bytes_per_sec)` disk tuple.
    pub fn from_profile_and_disk(
        profile: HardwareProfile,
        disk_tuple: (String, String, u64, u64, u64),
    ) -> Self {
        let now_ns = monotonic_now_ns();
        let unified = profile.is_unified_memory();
        let ram_bw = profile.estimated_host_ram_bandwidth_bytes_per_sec();
        let vram_bw = profile.estimated_device_bandwidth_bytes_per_sec();
        let effective_vram = profile.effective_device_vram_bytes();

        let mut stores = Vec::with_capacity(3);
        let mut links = Vec::with_capacity(3);

        if effective_vram > 0 && profile.accelerator != AcceleratorKind::CpuOnly {
            let vram_avail = if unified {
                effective_vram.min(profile.available_memory_bytes)
            } else {
                effective_vram
            };
            stores.push(PhysicalStore {
                id: "vram0".to_string(),
                kind: PhysicalStoreKind::DeviceVram,
                name: format!("{} Accelerator", profile.accelerator),
                mount_or_device: if unified {
                    "unified_gpu0".to_string()
                } else {
                    "gpu0".to_string()
                },
                sample: StoreSample {
                    timestamp_ns: now_ns,
                    total_bytes: effective_vram,
                    available_bytes: vram_avail,
                    bandwidth_bytes_per_sec: vram_bw.max(ram_bw),
                    is_unified_memory: unified,
                },
            });
        }

        stores.push(PhysicalStore {
            id: "ram0".to_string(),
            kind: PhysicalStoreKind::HostRam,
            name: "System DRAM".to_string(),
            mount_or_device: "numa0".to_string(),
            sample: StoreSample {
                timestamp_ns: now_ns,
                total_bytes: profile.total_memory_bytes,
                available_bytes: profile.available_memory_bytes,
                bandwidth_bytes_per_sec: ram_bw,
                is_unified_memory: unified,
            },
        });

        let (disk_name, disk_mount, disk_total, disk_avail, disk_bw) = disk_tuple;
        stores.push(PhysicalStore {
            id: "ssd0".to_string(),
            kind: PhysicalStoreKind::VolumeSsd,
            name: disk_name,
            mount_or_device: disk_mount,
            sample: StoreSample {
                timestamp_ns: now_ns,
                total_bytes: disk_total,
                available_bytes: disk_avail,
                bandwidth_bytes_per_sec: disk_bw,
                is_unified_memory: false,
            },
        });

        links.push(TransferLink {
            from_store_id: "ssd0".to_string(),
            to_store_id: "ram0".to_string(),
            bandwidth_bytes_per_sec: disk_bw.min(ram_bw),
            latency_ns: 45_000,
            zero_copy_shared: false,
        });

        if stores.iter().any(|s| s.kind == PhysicalStoreKind::DeviceVram) {
            let pcie_bw = if unified {
                ram_bw
            } else {
                24_000_000_000u64 // PCIe 4.0 x16 practical sustained DMA (~24 GB/s)
            };
            links.push(TransferLink {
                from_store_id: "ram0".to_string(),
                to_store_id: "vram0".to_string(),
                bandwidth_bytes_per_sec: pcie_bw,
                latency_ns: if unified { 100 } else { 8_000 },
                zero_copy_shared: unified,
            });
            links.push(TransferLink {
                from_store_id: "ssd0".to_string(),
                to_store_id: "vram0".to_string(),
                bandwidth_bytes_per_sec: disk_bw.min(pcie_bw),
                latency_ns: 55_000,
                zero_copy_shared: false,
            });
        }

        Self {
            profile,
            stores,
            links,
            sampled_at_ns: now_ns,
            is_unified_memory: unified,
        }
    }

    /// Constructs a deterministic synthetic Apple Silicon unified-memory topology for planning & tests.
    pub fn synthetic_apple_silicon(
        chip_name: &str,
        unified_ram_bytes: u64,
        available_ram_bytes: u64,
        unified_bandwidth_gbps: f64,
        nvme_available_bytes: u64,
        nvme_bandwidth_gbps: f64,
    ) -> Self {
        let now_ns = monotonic_now_ns();
        let wired_vram_bytes = ((unified_ram_bytes as f64) * 0.75) as u64;
        let wired_vram_avail = wired_vram_bytes.min(available_ram_bytes);
        let mem_bw = ((unified_bandwidth_gbps.max(10.0)) * 1_000_000_000.0) as u64;
        let ssd_bw = ((nvme_bandwidth_gbps.max(0.5)) * 1_000_000_000.0) as u64;
        let tier = HardwareProfile::classify_tier(
            unified_ram_bytes,
            12,
            AcceleratorKind::Metal,
            Some(wired_vram_bytes),
        );
        let profile = HardwareProfile {
            os: "macos".to_string(),
            arch: "aarch64".to_string(),
            cpu_brand: chip_name.to_string(),
            physical_cores: 12,
            logical_cores: 12,
            total_memory_bytes: unified_ram_bytes,
            available_memory_bytes: available_ram_bytes,
            accelerator: AcceleratorKind::Metal,
            gpu_vram_bytes: Some(wired_vram_bytes),
            tier,
        };

        let stores = vec![
            PhysicalStore {
                id: "vram0".to_string(),
                kind: PhysicalStoreKind::DeviceVram,
                name: format!("{chip_name} Metal Wired Pool"),
                mount_or_device: "unified_gpu0".to_string(),
                sample: StoreSample {
                    timestamp_ns: now_ns,
                    total_bytes: wired_vram_bytes,
                    available_bytes: wired_vram_avail,
                    bandwidth_bytes_per_sec: mem_bw,
                    is_unified_memory: true,
                },
            },
            PhysicalStore {
                id: "ram0".to_string(),
                kind: PhysicalStoreKind::HostRam,
                name: format!("{chip_name} Unified LPDDR"),
                mount_or_device: "unified_dram0".to_string(),
                sample: StoreSample {
                    timestamp_ns: now_ns,
                    total_bytes: unified_ram_bytes,
                    available_bytes: available_ram_bytes,
                    bandwidth_bytes_per_sec: mem_bw,
                    is_unified_memory: true,
                },
            },
            PhysicalStore {
                id: "ssd0".to_string(),
                kind: PhysicalStoreKind::VolumeSsd,
                name: "Apple Fabric NVMe".to_string(),
                mount_or_device: "/".to_string(),
                sample: StoreSample {
                    timestamp_ns: now_ns,
                    total_bytes: nvme_available_bytes.saturating_mul(2),
                    available_bytes: nvme_available_bytes,
                    bandwidth_bytes_per_sec: ssd_bw,
                    is_unified_memory: false,
                },
            },
        ];

        let links = vec![
            TransferLink {
                from_store_id: "ssd0".to_string(),
                to_store_id: "ram0".to_string(),
                bandwidth_bytes_per_sec: ssd_bw,
                latency_ns: 35_000,
                zero_copy_shared: false,
            },
            TransferLink {
                from_store_id: "ram0".to_string(),
                to_store_id: "vram0".to_string(),
                bandwidth_bytes_per_sec: mem_bw,
                latency_ns: 80,
                zero_copy_shared: true,
            },
            TransferLink {
                from_store_id: "ssd0".to_string(),
                to_store_id: "vram0".to_string(),
                bandwidth_bytes_per_sec: ssd_bw,
                latency_ns: 35_000,
                zero_copy_shared: false,
            },
        ];

        Self {
            profile,
            stores,
            links,
            sampled_at_ns: now_ns,
            is_unified_memory: true,
        }
    }

    /// Constructs a deterministic discrete-GPU + Host-RAM + NVMe-SSD topology for planning & tests.
    #[allow(clippy::too_many_arguments)]
    pub fn synthetic_discrete_gpu(
        gpu_name: &str,
        vram_bytes: u64,
        vram_bandwidth_gbps: f64,
        host_ram_bytes: u64,
        available_ram_bytes: u64,
        ram_bandwidth_gbps: f64,
        pcie_bandwidth_gbps: f64,
        ssd_available_bytes: u64,
        ssd_bandwidth_gbps: f64,
    ) -> Self {
        let now_ns = monotonic_now_ns();
        let vram_bw = ((vram_bandwidth_gbps.max(20.0)) * 1_000_000_000.0) as u64;
        let ram_bw = ((ram_bandwidth_gbps.max(10.0)) * 1_000_000_000.0) as u64;
        let pcie_bw = ((pcie_bandwidth_gbps.max(4.0)) * 1_000_000_000.0) as u64;
        let ssd_bw = ((ssd_bandwidth_gbps.max(0.5)) * 1_000_000_000.0) as u64;

        let tier = HardwareProfile::classify_tier(
            host_ram_bytes,
            8,
            AcceleratorKind::Cuda,
            Some(vram_bytes),
        );
        let profile = HardwareProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_brand: format!("Workstation + {gpu_name}"),
            physical_cores: 8,
            logical_cores: 16,
            total_memory_bytes: host_ram_bytes,
            available_memory_bytes: available_ram_bytes,
            accelerator: AcceleratorKind::Cuda,
            gpu_vram_bytes: Some(vram_bytes),
            tier,
        };

        let stores = vec![
            PhysicalStore {
                id: "vram0".to_string(),
                kind: PhysicalStoreKind::DeviceVram,
                name: gpu_name.to_string(),
                mount_or_device: "cuda:0".to_string(),
                sample: StoreSample {
                    timestamp_ns: now_ns,
                    total_bytes: vram_bytes,
                    available_bytes: vram_bytes,
                    bandwidth_bytes_per_sec: vram_bw,
                    is_unified_memory: false,
                },
            },
            PhysicalStore {
                id: "ram0".to_string(),
                kind: PhysicalStoreKind::HostRam,
                name: "System DDR5".to_string(),
                mount_or_device: "numa0".to_string(),
                sample: StoreSample {
                    timestamp_ns: now_ns,
                    total_bytes: host_ram_bytes,
                    available_bytes: available_ram_bytes,
                    bandwidth_bytes_per_sec: ram_bw,
                    is_unified_memory: false,
                },
            },
            PhysicalStore {
                id: "ssd0".to_string(),
                kind: PhysicalStoreKind::VolumeSsd,
                name: "PCIe NVMe SSD".to_string(),
                mount_or_device: "/nvme0".to_string(),
                sample: StoreSample {
                    timestamp_ns: now_ns,
                    total_bytes: ssd_available_bytes.saturating_mul(2),
                    available_bytes: ssd_available_bytes,
                    bandwidth_bytes_per_sec: ssd_bw,
                    is_unified_memory: false,
                },
            },
        ];

        let links = vec![
            TransferLink {
                from_store_id: "ssd0".to_string(),
                to_store_id: "ram0".to_string(),
                bandwidth_bytes_per_sec: ssd_bw.min(ram_bw),
                latency_ns: 40_000,
                zero_copy_shared: false,
            },
            TransferLink {
                from_store_id: "ram0".to_string(),
                to_store_id: "vram0".to_string(),
                bandwidth_bytes_per_sec: pcie_bw,
                latency_ns: 7_500,
                zero_copy_shared: false,
            },
            TransferLink {
                from_store_id: "ssd0".to_string(),
                to_store_id: "vram0".to_string(),
                bandwidth_bytes_per_sec: ssd_bw.min(pcie_bw),
                latency_ns: 48_000,
                zero_copy_shared: false,
            },
        ];

        Self {
            profile,
            stores,
            links,
            sampled_at_ns: now_ns,
            is_unified_memory: false,
        }
    }

    /// Constructs a deterministic CPU-only Host-RAM + SSD topology for planning & tests.
    pub fn synthetic_cpu_only(
        host_ram_bytes: u64,
        available_ram_bytes: u64,
        ram_bandwidth_gbps: f64,
        ssd_available_bytes: u64,
        ssd_bandwidth_gbps: f64,
    ) -> Self {
        let now_ns = monotonic_now_ns();
        let ram_bw = ((ram_bandwidth_gbps.max(5.0)) * 1_000_000_000.0) as u64;
        let ssd_bw = ((ssd_bandwidth_gbps.max(0.2)) * 1_000_000_000.0) as u64;
        let tier = HardwareProfile::classify_tier(
            host_ram_bytes,
            8,
            AcceleratorKind::CpuOnly,
            None,
        );
        let profile = HardwareProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_brand: "CPU Host".to_string(),
            physical_cores: 8,
            logical_cores: 16,
            total_memory_bytes: host_ram_bytes,
            available_memory_bytes: available_ram_bytes,
            accelerator: AcceleratorKind::CpuOnly,
            gpu_vram_bytes: None,
            tier,
        };

        let stores = vec![
            PhysicalStore {
                id: "ram0".to_string(),
                kind: PhysicalStoreKind::HostRam,
                name: "System DRAM".to_string(),
                mount_or_device: "numa0".to_string(),
                sample: StoreSample {
                    timestamp_ns: now_ns,
                    total_bytes: host_ram_bytes,
                    available_bytes: available_ram_bytes,
                    bandwidth_bytes_per_sec: ram_bw,
                    is_unified_memory: false,
                },
            },
            PhysicalStore {
                id: "ssd0".to_string(),
                kind: PhysicalStoreKind::VolumeSsd,
                name: "Local NVMe".to_string(),
                mount_or_device: "/".to_string(),
                sample: StoreSample {
                    timestamp_ns: now_ns,
                    total_bytes: ssd_available_bytes.saturating_mul(2),
                    available_bytes: ssd_available_bytes,
                    bandwidth_bytes_per_sec: ssd_bw,
                    is_unified_memory: false,
                },
            },
        ];

        let links = vec![TransferLink {
            from_store_id: "ssd0".to_string(),
            to_store_id: "ram0".to_string(),
            bandwidth_bytes_per_sec: ssd_bw.min(ram_bw),
            latency_ns: 45_000,
            zero_copy_shared: false,
        }];

        Self {
            profile,
            stores,
            links,
            sampled_at_ns: now_ns,
            is_unified_memory: false,
        }
    }

    /// Returns a projected `DeviceTopology` filtered to the selected device/store identifiers
    /// (retaining `HostRam` and `VolumeSsd` backing tiers unless explicitly overridden).
    pub fn with_active_devices(&self, active_ids: Option<&[String]>) -> Self {
        let Some(ids) = active_ids else {
            return self.clone();
        };
        let norm: Vec<String> = ids
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if norm.is_empty() || norm.iter().any(|s| s == "auto" || s == "all") {
            return self.clone();
        }

        let explicit_ssd = norm
            .iter()
            .any(|s| s.starts_with("ssd") || s == "volume_ssd");

        let mut filtered_stores = Vec::with_capacity(self.stores.len());
        for store in &self.stores {
            let sid = store.id.to_ascii_lowercase();
            let smount = store.mount_or_device.to_ascii_lowercase();
            let skind = store.kind.to_string();
            let keep = match store.kind {
                PhysicalStoreKind::DeviceVram => norm.iter().any(|sel| {
                    sel == &sid
                        || sel == &smount
                        || sel == &skind
                        || sel == "gpu"
                        || sel == "vram"
                }),
                PhysicalStoreKind::HostRam => true,
                PhysicalStoreKind::VolumeSsd => {
                    if explicit_ssd {
                        norm.iter()
                            .any(|sel| sel == &sid || sel == &smount || sel == &skind)
                    } else {
                        true
                    }
                }
            };
            if keep {
                filtered_stores.push(store.clone());
            }
        }

        let has_vram = filtered_stores
            .iter()
            .any(|s| s.kind == PhysicalStoreKind::DeviceVram);
        let mut profile = self.profile.clone();
        let is_unified_memory = if has_vram {
            self.is_unified_memory
        } else {
            profile.accelerator = AcceleratorKind::CpuOnly;
            profile.gpu_vram_bytes = None;
            profile.tier = HardwareProfile::classify_tier(
                profile.total_memory_bytes,
                profile.physical_cores,
                AcceleratorKind::CpuOnly,
                None,
            );
            for s in &mut filtered_stores {
                s.sample.is_unified_memory = false;
            }
            false
        };

        let links = self
            .links
            .iter()
            .filter(|l| {
                filtered_stores.iter().any(|s| s.id == l.from_store_id)
                    && filtered_stores.iter().any(|s| s.id == l.to_store_id)
            })
            .cloned()
            .collect();

        Self {
            profile,
            stores: filtered_stores,
            links,
            sampled_at_ns: self.sampled_at_ns,
            is_unified_memory,
        }
    }

    /// Looks up the primary `PhysicalStore` of `kind`.
    pub fn store(&self, kind: PhysicalStoreKind) -> Option<&PhysicalStore> {
        self.stores.iter().find(|s| s.kind == kind)
    }

    /// Available Device VRAM bytes (`0` on CPU-only topologies).
    pub fn device_vram_available_bytes(&self) -> u64 {
        self.store(PhysicalStoreKind::DeviceVram)
            .map_or(0, |s| s.sample.available_bytes)
    }

    /// Available Host DRAM bytes.
    pub fn host_ram_available_bytes(&self) -> u64 {
        self.store(PhysicalStoreKind::HostRam).map_or(
            self.profile.available_memory_bytes,
            |s| s.sample.available_bytes,
        )
    }

    /// Available local SSD volume bytes for memory-mapped streaming.
    pub fn ssd_available_bytes(&self) -> u64 {
        self.store(PhysicalStoreKind::VolumeSsd)
            .map_or(0, |s| s.sample.available_bytes)
    }

    /// Combined non-SSD fast memory capacity without double-counting unified memory pools!
    pub fn effective_fast_pool_bytes(&self) -> u64 {
        if self.is_unified_memory {
            self.host_ram_available_bytes()
        } else {
            self.device_vram_available_bytes()
                .saturating_add(self.host_ram_available_bytes())
        }
    }

    /// Streaming read bandwidth of `DeviceVram` in bytes/sec (`0` if absent).
    pub fn device_bandwidth_bytes_per_sec(&self) -> u64 {
        self.store(PhysicalStoreKind::DeviceVram)
            .map_or(0, |s| s.sample.bandwidth_bytes_per_sec)
    }

    /// Streaming read bandwidth of `HostRam` in bytes/sec.
    pub fn host_ram_bandwidth_bytes_per_sec(&self) -> u64 {
        self.store(PhysicalStoreKind::HostRam).map_or_else(
            || self.profile.estimated_host_ram_bandwidth_bytes_per_sec(),
            |s| s.sample.bandwidth_bytes_per_sec,
        )
    }

    /// Streaming read bandwidth of `VolumeSsd` in bytes/sec.
    pub fn ssd_bandwidth_bytes_per_sec(&self) -> u64 {
        self.store(PhysicalStoreKind::VolumeSsd)
            .map_or(2_500_000_000, |s| s.sample.bandwidth_bytes_per_sec)
    }

    /// Interconnect transfer bandwidth between `from` and `to` in bytes/sec.
    pub fn link_bandwidth_bytes_per_sec(
        &self,
        from: PhysicalStoreKind,
        to: PhysicalStoreKind,
    ) -> u64 {
        if from == to {
            return match from {
                PhysicalStoreKind::DeviceVram => self.device_bandwidth_bytes_per_sec(),
                PhysicalStoreKind::HostRam => self.host_ram_bandwidth_bytes_per_sec(),
                PhysicalStoreKind::VolumeSsd => self.ssd_bandwidth_bytes_per_sec(),
            };
        }
        let Some(from_store) = self.store(from) else {
            return 0;
        };
        let Some(to_store) = self.store(to) else {
            return 0;
        };
        self.links
            .iter()
            .find(|l| l.from_store_id == from_store.id && l.to_store_id == to_store.id)
            .map_or_else(
                || {
                    from_store
                        .sample
                        .bandwidth_bytes_per_sec
                        .min(to_store.sample.bandwidth_bytes_per_sec)
                },
                |l| l.bandwidth_bytes_per_sec,
            )
    }

    /// Rough peak quantized GEMM/GEMV compute throughput in TFLOPS for prefill/decode bounds.
    pub fn estimated_compute_tflops(&self) -> f64 {
        const GIB: u64 = 1024 * 1024 * 1024;
        match self.profile.accelerator {
            AcceleratorKind::Cuda | AcceleratorKind::Rocm => {
                let vram = self.device_vram_available_bytes();
                if vram >= 40 * GIB {
                    160.0
                } else if vram >= 20 * GIB {
                    82.0
                } else if vram >= 11 * GIB {
                    40.0
                } else {
                    24.0
                }
            }
            AcceleratorKind::Metal => match self.profile.tier {
                ComputeTier::Server => 54.0,
                ComputeTier::Workstation => 28.0,
                _ => 14.0,
            },
            AcceleratorKind::GenericGpu => 18.0,
            AcceleratorKind::CpuOnly => (self.profile.physical_cores.max(1) as f64) * 0.45,
        }
    }
}
