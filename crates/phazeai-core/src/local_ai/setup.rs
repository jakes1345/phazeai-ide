//! Set PhazeAI Local up for this machine in one step.
//!
//! [`plan`] reads what the machine has (OS and version, CPU, cores, RAM, GPU
//! and video memory, free disk) and says what PhazeAI would do: which
//! built-in model fits best, whether llama.cpp must be installed first, how
//! much to download, and how many CPU threads to use. [`run`] does it:
//! installs llama.cpp when it is missing, probes again (the GPU and its
//! memory are only visible to an installed `llama-server`), picks the model
//! for what it found, downloads and verifies it. [`SetupPlan::apply_to`]
//! writes the choice into `[local_ai]`; the caller saves the settings.
//!
//! Keeping the machine cool is part of the fit. The pick prefers the
//! strongest model that runs whole on the GPU; mixture-of-experts entries
//! such as gpt-oss 20B do a fraction of a dense model's work per token. When
//! a model runs partly or wholly on the CPU, the server gets one thread fewer
//! than the physical cores, so the editor keeps a core and the CPU is not
//! pinned at full load.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use super::catalog::{self, CatalogEntry, FitReport, Placement};
use super::download::{self, DownloadProgress};
use super::hardware::HardwareInfo;
use super::{human_bytes, install, LocalAiError, LocalAiSettings};

/// What setting up for this machine would do, or did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupPlan {
    /// The machine as probed (GPUs only once `llama-server` is installed).
    pub hardware: HardwareInfo,
    /// The built-in model that suits it best.
    pub model: &'static CatalogEntry,
    /// How it fits, at [`SetupPlan::ctx_size`].
    pub fit: FitReport,
    /// Context window it will run with: `[local_ai] ctx_size` if set, else
    /// the model's own.
    pub ctx_size: u32,
    /// `llama-server -t`, or `None` to leave it to llama.cpp.
    pub threads: Option<u32>,
    /// `llama-server` is not installed yet.
    pub install_server: bool,
    /// Bytes still to download, or `None` when the model is on disk.
    pub download_bytes: Option<u64>,
    /// `[local_ai] model` already names this model.
    pub already_selected: bool,
    /// `[local_ai] threads` already holds [`SetupPlan::threads`].
    pub threads_set: bool,
}

/// CPU threads for a model placed as `placement`: none when it runs whole on
/// the GPU (generation then barely uses the CPU), else one below the
/// physical cores, and never below one. `None` when the core count is unknown.
pub fn threads_for(hw: &HardwareInfo, placement: Placement) -> Option<u32> {
    if placement == Placement::Gpu {
        return None;
    }
    let cores = hw.physical_cores?;
    Some(cores.saturating_sub(1).max(1) as u32)
}

/// What setting up `hw` would do, given the current settings and what is on
/// disk. `server_installed`: a `llama-server` was found.
pub fn plan(
    hw: HardwareInfo,
    settings: &LocalAiSettings,
    models_dir: &Path,
    server_installed: bool,
) -> Result<SetupPlan, String> {
    let model = catalog::recommend(&hw).ok_or_else(|| {
        format!(
            "This machine doesn't have the memory for any built-in model ({} of RAM). \
             Use a cloud model instead.",
            super::hardware::gib(hw.total_ram)
        )
    })?;
    let ctx_size = settings.ctx_size.unwrap_or(model.ctx_size);
    let fit = catalog::fit(model, &hw, ctx_size);
    let threads = threads_for(&hw, fit.placement);
    let download_bytes = if download::is_downloaded(model, models_dir) {
        None
    } else {
        let have = download::partial_bytes(model, models_dir).unwrap_or(0);
        Some(model.download_size().saturating_sub(have))
    };
    Ok(SetupPlan {
        already_selected: settings.model.as_deref() == Some(model.id),
        threads_set: settings.threads == threads,
        hardware: hw,
        model,
        fit,
        ctx_size,
        threads,
        install_server: !server_installed,
        download_bytes,
    })
}

impl SetupPlan {
    /// Nothing left to do: llama.cpp installed, the model on disk and selected.
    pub fn is_done(&self) -> bool {
        !self.install_server
            && self.download_bytes.is_none()
            && self.already_selected
            && self.threads_set
    }

    /// The plan in plain words, one step per line.
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![format!("This machine: {}", self.hardware.summary())];
        out.push(format!(
            "Best fit: {}. {}",
            self.model.display_name, self.fit.reason
        ));
        if self.install_server {
            out.push(
                "Install llama.cpp first. It also shows PhazeAI your graphics card, so the \
                 pick may move to a model sized for its memory."
                    .into(),
            );
        }
        if let Some(bytes) = self.download_bytes {
            out.push(format!(
                "Download {} from Hugging Face (no account needed), verified by SHA-256.",
                human_bytes(bytes)
            ));
            if self.fit.disk_ok == Some(false) {
                out.push(format!(
                    "Not enough free disk for it: free up {} first ({} free now).",
                    human_bytes(
                        self.model.download_size()
                            + catalog::disk_margin(self.model.download_size())
                    ),
                    self.hardware.free_disk.map(human_bytes).unwrap_or_default()
                ));
            }
        }
        if let Some(t) = self.threads {
            out.push(format!(
                "Run it on {t} CPU threads, leaving a core free so the machine stays cool and \
                 the editor stays quick."
            ));
        }
        if self.is_done() {
            out.push(format!(
                "Already set up: {} runs with {} tokens of context.",
                self.model.display_name, self.ctx_size
            ));
        }
        out
    }

    /// Write the choice into `settings`: the model, and the thread cap.
    pub fn apply_to(&self, settings: &mut LocalAiSettings) {
        settings.model = Some(self.model.id.to_string());
        settings.threads = self.threads;
    }
}

/// Progress of [`run`].
#[derive(Debug, Clone)]
pub enum SetupEvent {
    /// Installing llama.cpp (`None` while the release is looked up).
    Installing(Option<DownloadProgress>),
    /// llama.cpp installed; the text describes the build.
    Installed(String),
    /// Reading the machine again, GPUs included.
    Probing,
    /// The model picked for what the probe found.
    Picked(&'static CatalogEntry),
    /// Downloading the model.
    Downloading(&'static CatalogEntry, DownloadProgress),
}

/// Set up for this machine: install llama.cpp if it is missing, probe the
/// machine with it, pick the best-fitting model and download it. Returns the
/// final plan; apply it with [`SetupPlan::apply_to`] and save the settings.
/// Blocks for the probe (up to 20 s); run it off the UI thread.
pub async fn run(
    settings: &LocalAiSettings,
    cancel: Arc<AtomicBool>,
    mut on_event: impl FnMut(SetupEvent),
) -> Result<SetupPlan, LocalAiError> {
    let path = std::env::var_os("PATH");
    let found = install::find_server_binary(
        settings.server_path.as_deref(),
        path.as_deref(),
        &super::llama_cpp_dir(),
    )?;
    if found.is_none() {
        on_event(SetupEvent::Installing(None));
        let installed = install::install_latest(&super::llama_cpp_dir(), true, cancel.clone(), {
            let on_event = &mut on_event;
            move |p| on_event(SetupEvent::Installing(Some(p)))
        })
        .await?;
        on_event(SetupEvent::Installed(installed.describe()));
    }
    on_event(SetupEvent::Probing);
    let hw = super::probe_machine(settings);
    let plan = plan(hw, settings, &super::models_dir(), true).map_err(LocalAiError::Other)?;
    on_event(SetupEvent::Picked(plan.model));
    if plan.fit.disk_ok == Some(false) {
        return Err(LocalAiError::InsufficientDisk {
            needed: plan.model.download_size() + catalog::disk_margin(plan.model.download_size()),
            available: plan.hardware.free_disk.unwrap_or(0),
        });
    }
    if plan.download_bytes.is_some() {
        let model = plan.model;
        download::download_model(model, &super::models_dir(), cancel, {
            let on_event = &mut on_event;
            move |p| on_event(SetupEvent::Downloading(model, p))
        })
        .await?;
    }
    Ok(SetupPlan {
        install_server: false,
        download_bytes: None,
        ..plan
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_ai::hardware::GpuDevice;
    use crate::local_ai::hardware::GIB;

    fn machine(ram_gib: u64, vram_mib: Option<u64>) -> HardwareInfo {
        HardwareInfo {
            total_ram: ram_gib * GIB,
            available_ram: ram_gib * GIB * 3 / 4,
            physical_cores: Some(6),
            logical_cores: 12,
            free_disk: Some(400 * GIB),
            os: "linux".into(),
            arch: "x86_64".into(),
            os_version: Some("Linux 22 Linux Mint".into()),
            cpu: Some("AMD Ryzen 5 3600 6-Core Processor".into()),
            gpus: vram_mib
                .map(|m| {
                    vec![GpuDevice {
                        name: "Vulkan0".into(),
                        description: "AMD Radeon RX 9060 XT (RADV GFX1200)".into(),
                        vram_total: m * 1024 * 1024,
                        vram_free: m * 1024 * 1024 - 300 * 1024 * 1024,
                    }]
                })
                .unwrap_or_default(),
        }
    }

    #[test]
    fn a_16_gb_card_gets_gpt_oss_whole_on_the_gpu_with_no_thread_cap() {
        let dir = tempfile::tempdir().unwrap();
        let p = plan(
            machine(32, Some(16_304)),
            &LocalAiSettings::default(),
            dir.path(),
            true,
        )
        .unwrap();
        assert_eq!(p.model.id, "gpt-oss-20b-mxfp4");
        assert_eq!(p.fit.placement, Placement::Gpu);
        assert_eq!(p.threads, None);
        assert_eq!(p.download_bytes, Some(p.model.download_size()));
        assert!(!p.install_server && !p.already_selected && !p.is_done());
        let text = p.lines().join("\n");
        assert!(text.contains("AMD Ryzen 5 3600"), "{text}");
        assert!(text.contains("Linux Mint"), "{text}");
        assert!(text.contains("RX 9060 XT"), "{text}");
        assert!(text.contains("Best fit: gpt-oss 20B"), "{text}");
        assert!(!text.contains("CPU threads"), "{text}");
    }

    #[test]
    fn without_a_gpu_the_cpu_keeps_a_core_free() {
        let dir = tempfile::tempdir().unwrap();
        let p = plan(
            machine(16, None),
            &LocalAiSettings::default(),
            dir.path(),
            false,
        )
        .unwrap();
        assert_eq!(p.fit.placement, Placement::Cpu);
        assert_eq!(p.threads, Some(5));
        assert!(p.install_server);
        let text = p.lines().join("\n");
        assert!(text.contains("Install llama.cpp first"), "{text}");
        assert!(text.contains("5 CPU threads"), "{text}");

        // One or unknown cores: never zero, and nothing when unknown.
        let mut one = machine(16, None);
        one.physical_cores = Some(1);
        assert_eq!(threads_for(&one, Placement::Cpu), Some(1));
        one.physical_cores = None;
        assert_eq!(threads_for(&one, Placement::Split), None);
    }

    #[test]
    fn applying_the_plan_makes_it_done() {
        let dir = tempfile::tempdir().unwrap();
        let hw = machine(16, None);
        let first = plan(hw.clone(), &LocalAiSettings::default(), dir.path(), true).unwrap();
        // Put the files on disk (sparse files of the exact sizes count).
        for part in first.model.parts() {
            let f = std::fs::File::create(dir.path().join(part.file)).unwrap();
            f.set_len(part.size).unwrap();
        }

        let mut settings = LocalAiSettings::default();
        first.apply_to(&mut settings);
        assert_eq!(settings.model.as_deref(), Some(first.model.id));
        assert_eq!(settings.threads, first.threads);
        let again = plan(hw, &settings, dir.path(), true).unwrap();
        assert!(again.is_done(), "{again:?}");
        assert!(again.lines().last().unwrap().starts_with("Already set up"));
    }

    #[test]
    fn a_partial_download_counts_only_what_is_left_and_ctx_override_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let hw = machine(16, None);
        let settings = LocalAiSettings {
            ctx_size: Some(8_192),
            ..Default::default()
        };
        let p = plan(hw.clone(), &settings, dir.path(), true).unwrap();
        let part = download::part_path(&download::model_path(p.model, dir.path()));
        std::fs::File::create(&part)
            .unwrap()
            .set_len(1_000_000)
            .unwrap();
        let p = plan(hw, &settings, dir.path(), true).unwrap();
        assert_eq!(p.download_bytes, Some(p.model.download_size() - 1_000_000));
        assert_eq!(p.ctx_size, 8_192);
    }

    #[test]
    fn a_full_disk_is_named_before_anything_starts() {
        let dir = tempfile::tempdir().unwrap();
        let mut hw = machine(16, None);
        hw.free_disk = Some(GIB);
        let p = plan(hw, &LocalAiSettings::default(), dir.path(), true).unwrap();
        let text = p.lines().join("\n");
        assert!(text.contains("Not enough free disk"), "{text}");
    }

    #[test]
    fn too_little_memory_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let err = plan(
            machine(1, None),
            &LocalAiSettings::default(),
            dir.path(),
            true,
        )
        .unwrap_err();
        assert!(err.contains("doesn't have the memory"), "{err}");
    }
}
