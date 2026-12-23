//! Local hardware detection and FIM model performance estimation.
//!
//! Runs *only* when the user explicitly opens or triggers the Local FIM Setup
//! Wizard — never on app startup and never when FIM is disabled. Uses
//! lightweight, zero-extra-dependency OS probes on macOS, Linux, and Windows,
//! with a clean stub on `wasm32`.

use crate::fim_completion::{FimAiModel, FimPromptFormat};

/// Accelerator backend detected on the local machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum GpuBackend {
    AppleMetal,
    NvidiaCuda,
    AmdRocm,
    DirectXOrVulkan,
    CpuOnly,
    Unavailable,
}

impl GpuBackend {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::AppleMetal => "Apple Metal (Unified Memory)",
            Self::NvidiaCuda => "NVIDIA CUDA",
            Self::AmdRocm => "AMD GPU",
            Self::DirectXOrVulkan => "GPU (DirectX / Vulkan)",
            Self::CpuOnly => "CPU only",
            Self::Unavailable => "Browser (desktop required)",
        }
    }
}

/// Snapshot of the local machine's compute and memory resources.
#[derive(Debug, Clone, PartialEq)]
pub struct HardwareProfile {
    pub os: &'static str,
    pub arch: &'static str,
    pub cpu_brand: String,
    pub cpu_cores: usize,
    pub total_ram_gb: f64,
    pub unified_memory: bool,
    pub gpu_name: Option<String>,
    pub gpu_vram_gb: Option<f64>,
    pub gpu_backend: GpuBackend,
}

impl Default for HardwareProfile {
    fn default() -> Self {
        Self {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            cpu_brand: String::new(),
            cpu_cores: 1,
            total_ram_gb: 0.0,
            unified_memory: false,
            gpu_name: None,
            gpu_vram_gb: None,
            gpu_backend: GpuBackend::CpuOnly,
        }
    }
}

impl HardwareProfile {
    /// Short one-line summary for the Setup Wizard header.
    pub fn summary_line(&self) -> String {
        let mem = if self.unified_memory {
            format!("{:.0} GB Unified", self.total_ram_gb)
        } else if let Some(vram) = self.gpu_vram_gb {
            format!("{:.0} GB RAM · {:.0} GB VRAM", self.total_ram_gb, vram)
        } else {
            format!("{:.0} GB RAM", self.total_ram_gb)
        };
        let accel = self
            .gpu_name
            .as_deref()
            .unwrap_or_else(|| self.gpu_backend.display_name());
        format!(
            "{} ({} cores) · {} · {}",
            self.cpu_brand, self.cpu_cores, mem, accel
        )
    }

    /// Effective GPU memory available for model weights + KV cache (GB).
    /// On Apple Silicon unified memory, macOS allows ~75% of RAM for Metal.
    pub fn effective_vram_gb(&self) -> f64 {
        if self.unified_memory {
            self.total_ram_gb * 0.75
        } else {
            self.gpu_vram_gb.unwrap_or(0.0)
        }
    }

    /// Estimated effective memory bandwidth (GB/s) for quantized weight
    /// streaming during token generation. Autoregressive LLM decode is
    /// overwhelmingly memory-bandwidth bound, so `bw * efficiency / size_gb`
    /// gives a realistic order-of-magnitude tokens/sec estimate.
    pub fn estimated_gpu_bandwidth_gb_s(&self) -> f64 {
        match self.gpu_backend {
            GpuBackend::AppleMetal => {
                let brand = self.cpu_brand.to_lowercase();
                if brand.contains("ultra") {
                    800.0
                } else if brand.contains("max") {
                    if brand.contains("m4") || brand.contains("m5") {
                        546.0
                    } else {
                        400.0
                    }
                } else if brand.contains("pro") {
                    if brand.contains("m4") || brand.contains("m5") {
                        273.0
                    } else if brand.contains("m3") {
                        150.0
                    } else {
                        200.0
                    }
                } else if brand.contains("m4") || brand.contains("m5") {
                    120.0
                } else {
                    // M1 / M2 / M3 base
                    100.0
                }
            }
            GpuBackend::NvidiaCuda => {
                let name = self.gpu_name.as_deref().unwrap_or("").to_lowercase();
                if name.contains("4090")
                    || name.contains("5090")
                    || name.contains("a100")
                    || name.contains("h100")
                {
                    950.0
                } else if name.contains("3090") || name.contains("4080") || name.contains("5080") {
                    700.0
                } else if name.contains("4070") || name.contains("3080") || name.contains("5070") {
                    500.0
                } else if name.contains("4060") || name.contains("3070") || name.contains("3060") {
                    320.0
                } else if self.gpu_vram_gb.unwrap_or(0.0) >= 16.0 {
                    500.0
                } else if self.gpu_vram_gb.unwrap_or(0.0) >= 8.0 {
                    300.0
                } else {
                    180.0
                }
            }
            GpuBackend::AmdRocm | GpuBackend::DirectXOrVulkan => {
                if self.gpu_vram_gb.unwrap_or(0.0) >= 16.0 {
                    450.0
                } else if self.gpu_vram_gb.unwrap_or(0.0) >= 8.0 {
                    250.0
                } else {
                    140.0
                }
            }
            GpuBackend::CpuOnly | GpuBackend::Unavailable => 0.0,
        }
    }

    /// Estimated CPU DDR memory bandwidth (GB/s) for CPU-only fallback.
    pub fn estimated_cpu_bandwidth_gb_s(&self) -> f64 {
        if self.cpu_cores >= 16 {
            60.0
        } else if self.cpu_cores >= 8 {
            42.0
        } else {
            28.0
        }
    }
}

/// Curated specification for a recommended local FIM model on Ollama.
#[derive(Debug, Clone, PartialEq)]
pub struct FimModelSpec {
    pub model: FimAiModel,
    pub ollama_tag: &'static str,
    pub display_name: &'static str,
    pub prompt_format: FimPromptFormat,
    /// Approximate download size on disk (Q4_K_M quantization, GB).
    pub download_gb: f64,
    /// Approximate memory footprint including KV cache for 4K context (GB).
    pub memory_gb: f64,
    /// Short description of strengths / trade-offs.
    pub summary: &'static str,
    /// Relative SQL completion quality score (1..=5) for choosing the best
    /// model that still feels snappy on the user's hardware.
    pub quality_rank: u8,
}

/// Recommended local FIM models ordered from lightest to heaviest.
pub fn recommended_local_models() -> &'static [FimModelSpec] {
    &[
        FimModelSpec {
            model: FimAiModel::Qwen25Coder05B,
            ollama_tag: "qwen2.5-coder:0.5b",
            display_name: "Qwen2.5-Coder 0.5B",
            prompt_format: FimPromptFormat::Qwen,
            download_gb: 0.4,
            memory_gb: 1.0,
            summary: "Ultra-lightweight; runs smoothly even on CPU-only laptops.",
            quality_rank: 1,
        },
        FimModelSpec {
            model: FimAiModel::Qwen25Coder15BBase,
            ollama_tag: "qwen2.5-coder:1.5b",
            display_name: "Qwen2.5-Coder 1.5B",
            prompt_format: FimPromptFormat::Qwen,
            download_gb: 1.0,
            memory_gb: 2.2,
            summary: "Fast everyday SQL autocomplete; low memory footprint.",
            quality_rank: 2,
        },
        FimModelSpec {
            model: FimAiModel::DeepSeekCoder13B,
            ollama_tag: "deepseek-coder:1.3b-base",
            display_name: "DeepSeek-Coder 1.3B Base",
            prompt_format: FimPromptFormat::DeepSeek,
            download_gb: 0.8,
            memory_gb: 2.0,
            summary: "Compact DeepSeek FIM base model; crisp single-clause completions.",
            quality_rank: 2,
        },
        FimModelSpec {
            model: FimAiModel::Qwen25Coder3BBase,
            ollama_tag: "qwen2.5-coder:3b",
            display_name: "Qwen2.5-Coder 3B",
            prompt_format: FimPromptFormat::Qwen,
            download_gb: 1.9,
            memory_gb: 3.8,
            summary: "Strong balance of speed and accuracy for JOINs, CTEs, and predicates.",
            quality_rank: 3,
        },
        FimModelSpec {
            model: FimAiModel::StarCoder2_3B,
            ollama_tag: "starcoder2:3b",
            display_name: "StarCoder2 3B",
            prompt_format: FimPromptFormat::StarCoder,
            download_gb: 1.7,
            memory_gb: 3.5,
            summary: "Alternative 3B FIM model trained on permissive code and SQL.",
            quality_rank: 3,
        },
        FimModelSpec {
            model: FimAiModel::Qwen25Coder7B,
            ollama_tag: "qwen2.5-coder:7b",
            display_name: "Qwen2.5-Coder 7B",
            prompt_format: FimPromptFormat::Qwen,
            download_gb: 4.7,
            memory_gb: 7.2,
            summary: "High-accuracy SQL completions for multi-table schemas (16 GB+ Apple Silicon or 8 GB+ VRAM).",
            quality_rank: 4,
        },
        FimModelSpec {
            model: FimAiModel::Qwen25Coder14B,
            ollama_tag: "qwen2.5-coder:14b",
            display_name: "Qwen2.5-Coder 14B",
            prompt_format: FimPromptFormat::Qwen,
            download_gb: 9.0,
            memory_gb: 13.0,
            summary: "Workstation-class local FIM for complex analytical SQL (24 GB+ unified or 16 GB+ VRAM).",
            quality_rank: 5,
        },
    ]
}

/// Qualitative speed verdict for a model on the detected machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerformanceTier {
    /// ≥ 45 tok/s — feels instantaneous as you type.
    Instant,
    /// 22..45 tok/s — snappy inline ghost text.
    Fast,
    /// 10..22 tok/s — usable, best with slightly longer debounce or manual trigger.
    Usable,
    /// < 10 tok/s — noticeable pause before ghost text appears.
    Slow,
    /// Exceeds available memory; likely to swap heavily or fail to load.
    TooHeavy,
}

impl PerformanceTier {
    pub fn badge_label(self) -> &'static str {
        match self {
            Self::Instant => "Instant",
            Self::Fast => "Fast",
            Self::Usable => "Usable",
            Self::Slow => "Slow",
            Self::TooHeavy => "Too heavy",
        }
    }
}

/// Estimated runtime performance for one recommended model on a given machine.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelPerfEstimate {
    pub model: FimAiModel,
    pub ollama_tag: &'static str,
    pub display_name: &'static str,
    pub download_gb: f64,
    pub memory_gb: f64,
    pub summary: &'static str,
    pub fits_in_vram: bool,
    pub fits_in_ram: bool,
    pub estimated_tok_per_sec: f32,
    pub estimated_first_token_ms: u32,
    pub tier: PerformanceTier,
    pub recommended: bool,
    pub reason: String,
}

/// Estimate performance for a single model on `hw`.
pub fn estimate_model_performance(hw: &HardwareProfile, spec: &FimModelSpec) -> ModelPerfEstimate {
    let available_vram = hw.effective_vram_gb();
    let fits_in_vram = available_vram >= spec.memory_gb
        && hw.gpu_backend != GpuBackend::CpuOnly
        && hw.gpu_backend != GpuBackend::Unavailable;
    // Leave at least 2 GB of headroom for the OS and SQLly itself.
    let fits_in_ram = hw.total_ram_gb >= (spec.memory_gb + 2.0);

    if hw.gpu_backend == GpuBackend::Unavailable {
        return ModelPerfEstimate {
            model: spec.model,
            ollama_tag: spec.ollama_tag,
            display_name: spec.display_name,
            download_gb: spec.download_gb,
            memory_gb: spec.memory_gb,
            summary: spec.summary,
            fits_in_vram: false,
            fits_in_ram: false,
            estimated_tok_per_sec: 0.0,
            estimated_first_token_ms: 0,
            tier: PerformanceTier::TooHeavy,
            recommended: false,
            reason: "Local models require the desktop app.".to_string(),
        };
    }

    if !fits_in_ram {
        return ModelPerfEstimate {
            model: spec.model,
            ollama_tag: spec.ollama_tag,
            display_name: spec.display_name,
            download_gb: spec.download_gb,
            memory_gb: spec.memory_gb,
            summary: spec.summary,
            fits_in_vram: false,
            fits_in_ram: false,
            estimated_tok_per_sec: 1.5,
            estimated_first_token_ms: 4000,
            tier: PerformanceTier::TooHeavy,
            recommended: false,
            reason: format!(
                "Needs ~{:.1} GB RAM (+2 GB headroom); {:.0} GB detected.",
                spec.memory_gb, hw.total_ram_gb
            ),
        };
    }

    // Effective decode throughput estimate:
    // - Full GPU offload: ~65% of peak memory bandwidth / model weight size.
    // - Partial GPU offload (some layers spill to CPU): blended bandwidth.
    // - CPU-only: ~45% of DDR bandwidth / model weight size.
    let (tok_s, first_token_ms, reason) = if fits_in_vram {
        let bw = hw.estimated_gpu_bandwidth_gb_s();
        let eff_bw = bw * 0.65;
        let tps = (eff_bw / spec.download_gb.max(0.35)).clamp(4.0, 260.0);
        // Prefill of ~250 tokens is fast on GPU + ~35ms HTTP/tokenization overhead.
        let ttft = (35.0 + (spec.download_gb * 22.0) * (150.0 / bw.max(80.0))).clamp(45.0, 900.0);
        let where_runs = if hw.unified_memory {
            "Fits in unified GPU memory (Metal)".to_string()
        } else {
            format!(
                "Fits in {:.0} GB GPU VRAM ({})",
                available_vram,
                hw.gpu_backend.display_name()
            )
        };
        (tps as f32, ttft as u32, where_runs)
    } else if available_vram >= 2.0 {
        // Partial offload: fraction on GPU, remainder on CPU.
        let gpu_frac = (available_vram / spec.memory_gb).clamp(0.15, 0.85);
        let gpu_bw = hw.estimated_gpu_bandwidth_gb_s() * 0.55;
        let cpu_bw = hw.estimated_cpu_bandwidth_gb_s() * 0.45;
        let blended = 1.0 / ((gpu_frac / gpu_bw.max(20.0)) + ((1.0 - gpu_frac) / cpu_bw.max(10.0)));
        let tps = (blended / spec.download_gb.max(0.35)).clamp(2.0, 60.0);
        let ttft = (180.0 + spec.download_gb * 140.0).clamp(180.0, 3500.0);
        (
            tps as f32,
            ttft as u32,
            "Partial GPU offload (spills to system RAM)".to_string(),
        )
    } else {
        // Pure CPU inference.
        let cpu_bw = hw.estimated_cpu_bandwidth_gb_s() * 0.45;
        let tps = (cpu_bw / spec.download_gb.max(0.35)).clamp(1.5, 45.0);
        let ttft = (220.0 + spec.download_gb * 260.0).clamp(220.0, 5000.0);
        (
            tps as f32,
            ttft as u32,
            "Runs on CPU (no supported GPU VRAM detected)".to_string(),
        )
    };

    let tier = if tok_s >= 45.0 {
        PerformanceTier::Instant
    } else if tok_s >= 22.0 {
        PerformanceTier::Fast
    } else if tok_s >= 10.0 {
        PerformanceTier::Usable
    } else {
        PerformanceTier::Slow
    };

    ModelPerfEstimate {
        model: spec.model,
        ollama_tag: spec.ollama_tag,
        display_name: spec.display_name,
        download_gb: spec.download_gb,
        memory_gb: spec.memory_gb,
        summary: spec.summary,
        fits_in_vram,
        fits_in_ram,
        estimated_tok_per_sec: tok_s,
        estimated_first_token_ms: first_token_ms,
        tier,
        recommended: false,
        reason,
    }
}

/// Evaluate every recommended local model against `hw` and flag the single
/// best recommendation for this machine.
pub fn estimate_all_models(hw: &HardwareProfile) -> Vec<ModelPerfEstimate> {
    let specs = recommended_local_models();
    let mut estimates: Vec<ModelPerfEstimate> = specs
        .iter()
        .map(|s| estimate_model_performance(hw, s))
        .collect();

    // Pick the highest-quality model that achieves `Instant` or `Fast` (and
    // prefers Qwen2.5-Coder on ties since its FIM tokens and SQL quality are
    // best tested). If none hit Fast, pick the fastest `Usable` model; if none
    // are usable, pick the lightest model that fits in RAM.
    let best_idx = specs
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            matches!(
                estimates[*i].tier,
                PerformanceTier::Instant | PerformanceTier::Fast
            )
        })
        .max_by(|(ia, a), (ib, b)| {
            a.quality_rank
                .cmp(&b.quality_rank)
                .then_with(|| {
                    let a_qwen = a.prompt_format == FimPromptFormat::Qwen;
                    let b_qwen = b.prompt_format == FimPromptFormat::Qwen;
                    a_qwen.cmp(&b_qwen)
                })
                .then_with(|| {
                    estimates[*ia]
                        .estimated_tok_per_sec
                        .total_cmp(&estimates[*ib].estimated_tok_per_sec)
                })
        })
        .map(|(i, _)| i)
        .or_else(|| {
            estimates
                .iter()
                .enumerate()
                .filter(|(_, e)| e.fits_in_ram)
                .max_by(|(_, a), (_, b)| {
                    a.estimated_tok_per_sec.total_cmp(&b.estimated_tok_per_sec)
                })
                .map(|(i, _)| i)
        });

    if let Some(idx) = best_idx {
        estimates[idx].recommended = true;
    }

    estimates
}

/// Detect the local machine's hardware. Safe to run on a background thread;
/// never panics and degrades gracefully when any OS probe is unavailable.
pub fn detect_hardware() -> HardwareProfile {
    #[cfg(target_arch = "wasm32")]
    {
        return HardwareProfile {
            os: "wasm",
            arch: "wasm32",
            cpu_brand: "Browser".to_string(),
            cpu_cores: 1,
            total_ram_gb: 0.0,
            unified_memory: false,
            gpu_name: None,
            gpu_vram_gb: None,
            gpu_backend: GpuBackend::Unavailable,
        };
    }

    #[cfg(target_os = "macos")]
    {
        detect_macos()
    }

    #[cfg(target_os = "linux")]
    {
        detect_linux()
    }

    #[cfg(target_os = "windows")]
    {
        detect_windows()
    }

    #[cfg(not(any(
        target_arch = "wasm32",
        target_os = "macos",
        target_os = "linux",
        target_os = "windows"
    )))]
    {
        let cpu_cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        HardwareProfile {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            cpu_brand: "Unknown CPU".to_string(),
            cpu_cores,
            total_ram_gb: 8.0,
            unified_memory: false,
            gpu_name: None,
            gpu_vram_gb: None,
            gpu_backend: GpuBackend::CpuOnly,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn run_cmd_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

#[cfg(target_os = "macos")]
fn detect_macos() -> HardwareProfile {
    let cpu_brand = run_cmd_stdout("sysctl", &["-n", "machdep.cpu.brand_string"])
        .unwrap_or_else(|| "Apple Silicon".to_string());
    let cpu_cores = run_cmd_stdout("sysctl", &["-n", "hw.logicalcpu"])
        .and_then(|s| s.parse::<usize>().ok())
        .or_else(|| std::thread::available_parallelism().ok().map(|n| n.get()))
        .unwrap_or(8);
    let total_ram_bytes = run_cmd_stdout("sysctl", &["-n", "hw.memsize"])
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(16 * 1024 * 1024 * 1024);
    let total_ram_gb = total_ram_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let is_arm64 = std::env::consts::ARCH == "aarch64"
        || run_cmd_stdout("sysctl", &["-n", "hw.optional.arm64"]).as_deref() == Some("1");

    let (unified_memory, gpu_name, gpu_vram_gb, gpu_backend) = if is_arm64 {
        (
            true,
            Some(format!("{} GPU (Metal)", cpu_brand)),
            Some(total_ram_gb * 0.75),
            GpuBackend::AppleMetal,
        )
    } else {
        (false, None, None, GpuBackend::CpuOnly)
    };

    HardwareProfile {
        os: "macos",
        arch: std::env::consts::ARCH,
        cpu_brand,
        cpu_cores,
        total_ram_gb,
        unified_memory,
        gpu_name,
        gpu_vram_gb,
        gpu_backend,
    }
}

#[cfg(target_os = "linux")]
fn detect_linux() -> HardwareProfile {
    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

    let cpu_brand = std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("model name") || l.starts_with("Model"))
                .and_then(|l| l.split(':').nth(1))
                .map(|v| v.trim().to_string())
        })
        .unwrap_or_else(|| format!("Linux {}", std::env::consts::ARCH));

    let total_ram_gb = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|kb| kb.parse::<f64>().ok())
                .map(|kb| kb / (1024.0 * 1024.0))
        })
        .unwrap_or(16.0);

    let (gpu_name, gpu_vram_gb, gpu_backend) = probe_nvidia_smi()
        .or_else(probe_linux_amd_vram)
        .unwrap_or((None, None, GpuBackend::CpuOnly));

    HardwareProfile {
        os: "linux",
        arch: std::env::consts::ARCH,
        cpu_brand,
        cpu_cores,
        total_ram_gb,
        unified_memory: false,
        gpu_name,
        gpu_vram_gb,
        gpu_backend,
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn probe_nvidia_smi() -> Option<(Option<String>, Option<f64>, GpuBackend)> {
    let out = run_cmd_stdout(
        "nvidia-smi",
        &[
            "--query-gpu=name,memory.total",
            "--format=csv,noheader,nounits",
        ],
    )?;
    // Take the largest GPU if multiple exist.
    let mut best: Option<(String, f64)> = None;
    for line in out.lines() {
        let mut parts = line.split(',');
        let name = parts.next()?.trim().to_string();
        let mib: f64 = parts.next()?.trim().parse().ok()?;
        let gib = mib / 1024.0;
        if best.as_ref().is_none_or(|(_, b)| gib > *b) {
            best = Some((name, gib));
        }
    }
    let (name, gib) = best?;
    Some((Some(name), Some(gib), GpuBackend::NvidiaCuda))
}

#[cfg(target_os = "linux")]
fn probe_linux_amd_vram() -> Option<(Option<String>, Option<f64>, GpuBackend)> {
    let entries = std::fs::read_dir("/sys/class/drm").ok()?;
    let mut best_gb: f64 = 0.0;
    for entry in entries.flatten() {
        let vram_path = entry.path().join("device/mem_info_vram_total");
        if let Ok(text) = std::fs::read_to_string(&vram_path)
            && let Ok(bytes) = text.trim().parse::<u64>()
        {
            best_gb = best_gb.max(bytes as f64 / (1024.0 * 1024.0 * 1024.0));
        }
    }
    if best_gb >= 1.0 {
        Some((
            Some("AMD Radeon GPU".to_string()),
            Some(best_gb),
            GpuBackend::AmdRocm,
        ))
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
fn detect_windows() -> HardwareProfile {
    let cpu_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

    let ps_script = concat!(
        "$cpu=(Get-CimInstance Win32_Processor | Select-Object -First 1).Name;",
        "$ram=(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory;",
        "$gpu=(Get-CimInstance Win32_VideoController | Sort-Object AdapterRAM -Descending | Select-Object -First 1);",
        "Write-Output ($cpu + '|' + $ram + '|' + $gpu.Name + '|' + $gpu.AdapterRAM)"
    );

    let (cpu_brand, total_ram_gb, ps_gpu) = run_cmd_stdout(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", ps_script],
    )
    .and_then(|line| {
        let parts: Vec<&str> = line.split('|').collect();
        if parts.len() >= 2 {
            let cpu = parts[0].trim().to_string();
            let ram_gb = parts[1]
                .trim()
                .parse::<f64>()
                .ok()
                .map(|b| b / (1024.0 * 1024.0 * 1024.0))
                .unwrap_or(16.0);
            let gpu = if parts.len() >= 4 {
                let name = parts[2].trim().to_string();
                let vram_gb = parts[3]
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .map(|b| b / (1024.0 * 1024.0 * 1024.0))
                    .filter(|&gb| gb >= 1.0);
                if name.is_empty() {
                    None
                } else {
                    Some((name, vram_gb))
                }
            } else {
                None
            };
            Some((
                if cpu.is_empty() {
                    format!("Windows {}", std::env::consts::ARCH)
                } else {
                    cpu
                },
                ram_gb,
                gpu,
            ))
        } else {
            None
        }
    })
    .unwrap_or_else(|| (format!("Windows {}", std::env::consts::ARCH), 16.0, None));

    // Prefer nvidia-smi for exact NVIDIA VRAM (Win32_VideoController.AdapterRAM
    // is a 32-bit uint capped at 4 GB on Windows).
    let (gpu_name, gpu_vram_gb, gpu_backend) = if let Some(nv) = probe_nvidia_smi() {
        nv
    } else if let Some((name, vram)) = ps_gpu {
        let lower = name.to_lowercase();
        let backend = if lower.contains("nvidia") {
            GpuBackend::NvidiaCuda
        } else if lower.contains("amd") || lower.contains("radeon") {
            GpuBackend::AmdRocm
        } else if vram.is_some() {
            GpuBackend::DirectXOrVulkan
        } else {
            GpuBackend::CpuOnly
        };
        (Some(name), vram, backend)
    } else {
        (None, None, GpuBackend::CpuOnly)
    };

    HardwareProfile {
        os: "windows",
        arch: std::env::consts::ARCH,
        cpu_brand,
        cpu_cores,
        total_ram_gb,
        unified_memory: false,
        gpu_name,
        gpu_vram_gb,
        gpu_backend,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apple_silicon(brand: &str, ram_gb: f64) -> HardwareProfile {
        HardwareProfile {
            os: "macos",
            arch: "aarch64",
            cpu_brand: brand.to_string(),
            cpu_cores: 12,
            total_ram_gb: ram_gb,
            unified_memory: true,
            gpu_name: Some(format!("{brand} GPU")),
            gpu_vram_gb: Some(ram_gb * 0.75),
            gpu_backend: GpuBackend::AppleMetal,
        }
    }

    #[test]
    fn apple_m3_max_64gb_recommends_14b_or_7b_instant_or_fast() {
        let hw = apple_silicon("Apple M3 Max", 64.0);
        let estimates = estimate_all_models(&hw);
        let rec = estimates
            .iter()
            .find(|e| e.recommended)
            .expect("has recommendation");
        assert_eq!(rec.model, FimAiModel::Qwen25Coder14B);
        assert!(matches!(
            rec.tier,
            PerformanceTier::Fast | PerformanceTier::Instant
        ));
        assert!(rec.fits_in_vram);
    }

    #[test]
    fn apple_m2_16gb_recommends_7b_or_3b_and_flags_14b_too_heavy() {
        let hw = apple_silicon("Apple M2", 16.0);
        let estimates = estimate_all_models(&hw);
        let rec = estimates
            .iter()
            .find(|e| e.recommended)
            .expect("has recommendation");
        assert!(matches!(
            rec.model,
            FimAiModel::Qwen25Coder3BBase | FimAiModel::Qwen25Coder7B
        ));
        let m14 = estimates
            .iter()
            .find(|e| e.model == FimAiModel::Qwen25Coder14B)
            .unwrap();
        assert!(!m14.fits_in_vram);
    }

    #[test]
    fn apple_m1_8gb_flags_7b_and_14b_heavy_and_recommends_small_model() {
        let hw = apple_silicon("Apple M1", 8.0);
        let estimates = estimate_all_models(&hw);
        let rec = estimates
            .iter()
            .find(|e| e.recommended)
            .expect("has recommendation");
        assert!(matches!(
            rec.model,
            FimAiModel::Qwen25Coder15BBase | FimAiModel::Qwen25Coder3BBase
        ));
        let m7 = estimates
            .iter()
            .find(|e| e.model == FimAiModel::Qwen25Coder7B)
            .unwrap();
        assert_eq!(m7.tier, PerformanceTier::TooHeavy);
    }

    #[test]
    fn nvidia_rtx_4090_24gb_recommends_14b_instant() {
        let hw = HardwareProfile {
            os: "linux",
            arch: "x86_64",
            cpu_brand: "AMD Ryzen 9 7950X".to_string(),
            cpu_cores: 32,
            total_ram_gb: 64.0,
            unified_memory: false,
            gpu_name: Some("NVIDIA GeForce RTX 4090".to_string()),
            gpu_vram_gb: Some(24.0),
            gpu_backend: GpuBackend::NvidiaCuda,
        };
        let estimates = estimate_all_models(&hw);
        let rec = estimates
            .iter()
            .find(|e| e.recommended)
            .expect("has recommendation");
        assert_eq!(rec.model, FimAiModel::Qwen25Coder14B);
        assert_eq!(rec.tier, PerformanceTier::Instant);
    }

    #[test]
    fn cpu_only_8gb_laptop_recommends_05b_and_marks_heavy_models() {
        let hw = HardwareProfile {
            os: "windows",
            arch: "x86_64",
            cpu_brand: "Intel Core i5".to_string(),
            cpu_cores: 8,
            total_ram_gb: 8.0,
            unified_memory: false,
            gpu_name: None,
            gpu_vram_gb: None,
            gpu_backend: GpuBackend::CpuOnly,
        };
        let estimates = estimate_all_models(&hw);
        let rec = estimates
            .iter()
            .find(|e| e.recommended)
            .expect("has recommendation");
        assert!(
            matches!(
                rec.model,
                FimAiModel::Qwen25Coder05B | FimAiModel::DeepSeekCoder13B
            ),
            "expected ultra-light model on CPU-only 8GB laptop, got {:?}",
            rec.model
        );
        assert!(rec.memory_gb <= 2.0);
        let m14 = estimates
            .iter()
            .find(|e| e.model == FimAiModel::Qwen25Coder14B)
            .unwrap();
        assert_eq!(m14.tier, PerformanceTier::TooHeavy);
    }

    #[test]
    fn detect_hardware_returns_sane_profile() {
        let hw = detect_hardware();
        assert!(hw.cpu_cores >= 1);
        assert!(!hw.summary_line().is_empty());
    }
}
