//! `egui` / `eframe` application UI and background worker orchestration for `larp-launcher`.
//!
//! Copyright (C) 2026 Larp contributors (GPL-3.0-or-later).
//! Guided single-window flow inspired by Foxhound (`readmet3xt-lab/foxhound`, GPL-3.0-or-later).
//! UI rendered with `eframe` / `egui` (MIT OR Apache-2.0).

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};

use larp_core::i18n;

use crate::actions::{
    self, ElevationOutcome, ExitDiagnosis, LaunchParams,
};
use crate::config::{
    BudgetSelection, ConfigLocation, ConsoleSelection, LauncherConfig, OptionalSdkStatus,
    resolve_dlss_dir, resolve_fsr_dir,
};
use crate::detect::{
    self, GameDirStatus, GpuInfo, GpuVendor, NvHeapStatus, RuntimeStatus,
};

const BG_CANVAS: Color32 = Color32::from_rgb(18, 21, 27);
const BG_CARD: Color32 = Color32::from_rgb(26, 30, 39);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(48, 55, 70);
const TEXT_MUTED: Color32 = Color32::from_rgb(154, 165, 184);
const ACCENT_BLUE: Color32 = Color32::from_rgb(56, 139, 253);
const STATE_OK: Color32 = Color32::from_rgb(63, 185, 80);
const STATE_WARN: Color32 = Color32::from_rgb(210, 153, 34);
const STATE_ERR: Color32 = Color32::from_rgb(248, 81, 73);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Setup,
    Diagnostics,
}

enum BgEvent {
    GpuDetected(Option<GpuInfo>),
    NvHeapChecked(NvHeapStatus),
    CacheMeasured(u64),
    CacheCleared(Result<u64, String>),
    NvFixFinished(Result<ElevationOutcome, String>),
    AgilityFinished(Result<(), String>),
    ZipLogsFinished(Result<String, String>),
    GameExited(Result<i32, String>),
}

pub struct LauncherApp {
    launcher_dir: PathBuf,
    config_loc: ConfigLocation,
    cfg: LauncherConfig,

    tab: Tab,
    gpu: Option<GpuInfo>,
    runtime: RuntimeStatus,
    game_status: GameDirStatus,
    dlss_status: OptionalSdkStatus,
    fsr_status: OptionalSdkStatus,
    nv_heap: NvHeapStatus,
    cache_bytes: Option<u64>,

    show_clear_cache_modal: bool,
    d3d12_busy: bool,
    nv_busy: bool,
    zip_busy: bool,
    game_running: bool,

    status_banner: Option<(bool, String)>,
    last_exit_code: Option<i32>,
    zip_result: Option<(bool, String)>,

    tx: Sender<BgEvent>,
    rx: Receiver<BgEvent>,
}

impl LauncherApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        launcher_dir: PathBuf,
        config_loc: ConfigLocation,
        cfg: LauncherConfig,
    ) -> Self {
        apply_theme(&cc.egui_ctx);

        let (tx, rx) = mpsc::channel();
        let runtime = detect::inspect_runtime(&launcher_dir);
        let runtime_root = runtime.runtime_root().map(PathBuf::from);
        let game_status = detect::inspect_game_dir(cfg.game_dir.as_deref());
        let dlss_status = resolve_dlss_dir(cfg.dlss_dir.as_deref(), runtime_root.as_deref());
        let fsr_status = resolve_fsr_dir(cfg.fsr_dir.as_deref(), runtime_root.as_deref());

        let app = Self {
            launcher_dir,
            config_loc,
            cfg,
            tab: Tab::Setup,
            gpu: None,
            runtime,
            game_status,
            dlss_status,
            fsr_status,
            nv_heap: NvHeapStatus::Checking,
            cache_bytes: None,
            show_clear_cache_modal: false,
            d3d12_busy: false,
            nv_busy: false,
            zip_busy: false,
            game_running: false,
            status_banner: None,
            last_exit_code: None,
            zip_result: None,
            tx,
            rx,
        };

        app.spawn_gpu_detect(&cc.egui_ctx);
        app.spawn_nv_check(&cc.egui_ctx);
        app.spawn_cache_measure(&cc.egui_ctx);
        app
    }

    fn spawn_gpu_detect(&self, ctx: &egui::Context) {
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let gpu = detect::detect_gpu();
            let _ = tx.send(BgEvent::GpuDetected(gpu));
            ctx.request_repaint();
        });
    }

    fn spawn_nv_check(&self, ctx: &egui::Context) {
        let Some(larp_exe) = self.runtime.larp_exe.clone() else {
            return;
        };
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let status = detect::query_nv_heap(&larp_exe);
            let _ = tx.send(BgEvent::NvHeapChecked(status));
            ctx.request_repaint();
        });
    }

    fn spawn_cache_measure(&self, ctx: &egui::Context) {
        let Some(cache_dir) = self.cfg.effective_cache_dir() else {
            return;
        };
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let bytes = actions::measure_cache_bytes(&cache_dir);
            let _ = tx.send(BgEvent::CacheMeasured(bytes));
            ctx.request_repaint();
        });
    }

    fn save_config(&mut self) {
        if let Err(err) = self.cfg.save(&self.config_loc.path) {
            self.status_banner = Some((false, format!("{err:#}")));
        }
    }

    fn refresh_paths(&mut self, ctx: &egui::Context) {
        self.runtime = detect::inspect_runtime(&self.launcher_dir);
        let runtime_root = self.runtime.runtime_root().map(PathBuf::from);
        self.game_status = detect::inspect_game_dir(self.cfg.game_dir.as_deref());
        self.dlss_status = resolve_dlss_dir(self.cfg.dlss_dir.as_deref(), runtime_root.as_deref());
        self.fsr_status = resolve_fsr_dir(self.cfg.fsr_dir.as_deref(), runtime_root.as_deref());
        self.spawn_cache_measure(ctx);
    }

    fn drain_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                BgEvent::GpuDetected(gpu) => self.gpu = gpu,
                BgEvent::NvHeapChecked(nv) => self.nv_heap = nv,
                BgEvent::CacheMeasured(bytes) => self.cache_bytes = Some(bytes),
                BgEvent::CacheCleared(res) => {
                    match res {
                        Ok(freed) => {
                            let msg = i18n::format(
                                "launcher.cache.cleared",
                                &[&actions::format_bytes(freed)],
                            );
                            self.status_banner = Some((true, msg));
                            self.cache_bytes = Some(0);
                        }
                        Err(e) => self.status_banner = Some((false, e)),
                    }
                    self.spawn_cache_measure(ctx);
                }
                BgEvent::NvFixFinished(res) => {
                    self.nv_busy = false;
                    match res {
                        Ok(ElevationOutcome::Success) => {
                            self.nv_heap = NvHeapStatus::Checking;
                            self.spawn_nv_check(ctx);
                        }
                        Ok(ElevationOutcome::Cancelled) => {
                            self.status_banner =
                                Some((false, i18n::text("launcher.nv.uac_cancelled").to_owned()));
                        }
                        Err(e) => {
                            self.status_banner =
                                Some((false, i18n::format("launcher.nv.fix_err", &[&e])));
                        }
                    }
                }
                BgEvent::AgilityFinished(res) => {
                    self.d3d12_busy = false;
                    match res {
                        Ok(()) => {
                            self.runtime = detect::inspect_runtime(&self.launcher_dir);
                            self.status_banner =
                                Some((true, i18n::text("launcher.d3d12.ready").to_owned()));
                        }
                        Err(e) => {
                            self.status_banner =
                                Some((false, i18n::format("launcher.d3d12.download_err", &[&e])));
                        }
                    }
                }
                BgEvent::ZipLogsFinished(res) => {
                    self.zip_busy = false;
                    match res {
                        Ok(path) => {
                            self.zip_result =
                                Some((true, i18n::format("launcher.diag.zip_done", &[&path])));
                        }
                        Err(e) => {
                            self.zip_result =
                                Some((false, i18n::format("launcher.diag.zip_err", &[&e])));
                        }
                    }
                }
                BgEvent::GameExited(res) => {
                    self.game_running = false;
                    match res {
                        Ok(code) => {
                            self.last_exit_code = Some(code);
                            if code != 0 {
                                self.tab = Tab::Diagnostics;
                                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                            } else {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                            }
                        }
                        Err(e) => {
                            self.status_banner = Some((false, e));
                            self.tab = Tab::Diagnostics;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        }
                    }
                    self.spawn_cache_measure(ctx);
                }
            }
        }
    }

    fn trigger_d3d12_install(&mut self, ctx: &egui::Context) {
        if self.d3d12_busy {
            return;
        }
        let target_root = self
            .runtime
            .runtime_root()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.launcher_dir.clone());
        self.d3d12_busy = true;
        self.status_banner = None;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let res = actions::install_agility_sdk(&target_root).map_err(|e| format!("{e:#}"));
            let _ = tx.send(BgEvent::AgilityFinished(res));
            ctx.request_repaint();
        });
    }

    fn trigger_nv_fix(&mut self, ctx: &egui::Context) {
        if self.nv_busy {
            return;
        }
        let Some(larp_exe) = self.runtime.larp_exe.clone() else {
            return;
        };
        let mb = detect::recommend_profile(self.gpu.as_ref()).nv_heap_mb;
        self.nv_busy = true;
        self.status_banner = None;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let res = actions::run_nv_profile_elevated(&larp_exe, mb).map_err(|e| format!("{e:#}"));
            let _ = tx.send(BgEvent::NvFixFinished(res));
            ctx.request_repaint();
        });
    }

    fn trigger_clear_cache(&mut self, ctx: &egui::Context) {
        let (Some(cache), Some(data)) = (self.cfg.effective_cache_dir(), self.cfg.effective_data_dir()) else {
            return;
        };
        let game = self.cfg.game_dir.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let res = actions::clear_cache(&cache, &data, game.as_deref()).map_err(|e| format!("{e:#}"));
            let _ = tx.send(BgEvent::CacheCleared(res));
            ctx.request_repaint();
        });
    }

    fn trigger_zip_logs(&mut self, ctx: &egui::Context) {
        if self.zip_busy {
            return;
        }
        let (Some(larp_exe), Some(data_dir)) =
            (self.runtime.larp_exe.clone(), self.cfg.effective_data_dir())
        else {
            return;
        };
        self.zip_busy = true;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let res = actions::run_zip_logs(&larp_exe, &data_dir).map_err(|e| format!("{e:#}"));
            let _ = tx.send(BgEvent::ZipLogsFinished(res));
            ctx.request_repaint();
        });
    }

    fn launch_blocker(&self) -> Option<String> {
        if self.runtime.larp_exe.is_none() {
            return Some(i18n::text("launcher.larp_exe.missing").to_owned());
        }
        if self.runtime.shader_replace_dir.is_none() {
            return Some(i18n::text("launcher.shader_replace.missing").to_owned());
        }
        if self.runtime.d3d12_core_dll.is_none() {
            return Some(i18n::text("launcher.d3d12.missing").to_owned());
        }
        match &self.game_status {
            GameDirStatus::Unset => Some(i18n::text("launcher.game.missing").to_owned()),
            GameDirStatus::NoExecutable => Some(i18n::text("launcher.game.no_exe").to_owned()),
            GameDirStatus::ReadyManifest { .. } | GameDirStatus::ReadyFallback { .. } => None,
        }
    }

    fn trigger_launch(&mut self, ctx: &egui::Context) {
        if self.game_running || self.launch_blocker().is_some() {
            return;
        }
        let (Some(larp_exe), Some(shader_replace), Some(game_dir), Some(game_exe), Some(data_dir), Some(cache_dir)) = (
            self.runtime.larp_exe.as_ref(),
            self.runtime.shader_replace_dir.as_ref(),
            self.cfg.game_dir.as_ref(),
            self.game_status.executable(),
            self.cfg.effective_data_dir(),
            self.cfg.effective_cache_dir(),
        ) else {
            return;
        };

        let console = actions::effective_console(self.cfg.console_mode, self.gpu.as_ref());
        let stream_budget_mb = actions::effective_stream_budget(self.cfg.stream_budget, self.gpu.as_ref());
        let dlss_dir = self.dlss_status.resolved_path();
        let fsr_dir = self.fsr_status.resolved_path();

        let params = LaunchParams {
            larp_exe,
            game_dir,
            game_exe,
            data_dir: &data_dir,
            cache_dir: &cache_dir,
            dlss_dir,
            fsr_dir,
            shader_replace_dir: shader_replace,
            console,
            stream_budget_mb,
            language: &self.cfg.language,
        };

        match actions::spawn_larp(&params) {
            Ok(mut child) => {
                if self.cfg.close_on_launch {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                self.game_running = true;
                self.status_banner = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                let tx = self.tx.clone();
                let ctx = ctx.clone();
                thread::spawn(move || {
                    let res = child
                        .wait()
                        .map(|st| st.code().unwrap_or(-1))
                        .map_err(|e| e.to_string());
                    let _ = tx.send(BgEvent::GameExited(res));
                    ctx.request_repaint();
                });
            }
            Err(e) => {
                self.status_banner = Some((false, format!("{e:#}")));
            }
        }
    }
}

impl eframe::App for LauncherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events(ctx);

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG_CANVAS).inner_margin(egui::Margin::same(16)))
            .show(ctx, |ui| {
                self.draw_header(ui);
                ui.add_space(10.0);
                self.draw_tabs(ui);
                ui.add_space(10.0);

                if let Some((ok, msg)) = self.status_banner.clone() {
                    let color = if ok { STATE_OK } else { STATE_ERR };
                    card_frame(color).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(msg).color(color).strong());
                        });
                    });
                    ui.add_space(8.0);
                }

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        match self.tab {
                            Tab::Setup => self.draw_setup_tab(ui, ctx),
                            Tab::Diagnostics => self.draw_diagnostics_tab(ui, ctx),
                        }
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(i18n::text("launcher.credits"))
                                .small()
                                .color(TEXT_MUTED),
                        );
                    });
            });

        if self.show_clear_cache_modal {
            self.draw_clear_cache_modal(ctx);
        }
    }
}

impl LauncherApp {
    fn draw_header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(i18n::text("launcher.title")).size(22.0).strong());
                    if self.config_loc.portable {
                        ui.label(
                            RichText::new(i18n::text("launcher.portable_badge"))
                                .small()
                                .color(ACCENT_BLUE),
                        );
                    }
                });
                ui.label(
                    RichText::new(i18n::text("launcher.subtitle"))
                        .small()
                        .color(TEXT_MUTED),
                );
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let current_label = if self.cfg.language.eq_ignore_ascii_case("auto") {
                    i18n::text("launcher.lang.auto").to_owned()
                } else {
                    i18n::language_name(&self.cfg.language)
                        .unwrap_or(&self.cfg.language)
                        .to_owned()
                };

                let prev = self.cfg.language.clone();
                egui::ComboBox::from_id_salt("launcher_language")
                    .selected_text(current_label)
                    .width(170.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.cfg.language,
                            "auto".to_owned(),
                            i18n::text("launcher.lang.auto"),
                        );
                        for (tag, name) in i18n::languages() {
                            ui.selectable_value(
                                &mut self.cfg.language,
                                tag.to_owned(),
                                format!("{name} ({tag})"),
                            );
                        }
                    });
                ui.label(RichText::new(i18n::text("launcher.lang.label")).color(TEXT_MUTED));

                if self.cfg.language != prev {
                    i18n::set_language(Some(&self.cfg.language));
                    self.save_config();
                }
            });
        });
    }

    fn draw_tabs(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            for (tab, key) in [
                (Tab::Setup, "launcher.tab.setup"),
                (Tab::Diagnostics, "launcher.tab.diag"),
            ] {
                let selected = self.tab == tab;
                let text = RichText::new(i18n::text(key)).strong();
                let btn = egui::Button::new(if selected {
                    text.color(Color32::WHITE)
                } else {
                    text.color(TEXT_MUTED)
                })
                .fill(if selected { ACCENT_BLUE } else { BG_CARD })
                .min_size(Vec2::new(130.0, 30.0));
                if ui.add(btn).clicked() {
                    self.tab = tab;
                }
            }
        });
    }

    fn draw_setup_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.draw_health_card(ui, ctx);
        ui.add_space(10.0);
        self.draw_paths_card(ui, ctx);
        ui.add_space(10.0);
        self.draw_preset_launch_card(ui, ctx);
    }

    fn draw_health_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        card_frame(BORDER_SUBTLE).show(ui, |ui| {
            ui.label(RichText::new(i18n::text("launcher.health.title")).size(15.0).strong());
            ui.add_space(6.0);

            // GPU summary
            match &self.gpu {
                Some(gpu) => {
                    ui.label(i18n::format(
                        "launcher.gpu.line",
                        &[&gpu.name, &gpu.vram_mb],
                    ));
                    if gpu.has_multiple_gpus {
                        ui.label(
                            RichText::new(i18n::text("launcher.gpu.dual_hint"))
                                .small()
                                .color(STATE_WARN),
                        );
                    }
                }
                None => {
                    ui.label(RichText::new(i18n::text("launcher.gpu.unknown")).color(TEXT_MUTED));
                }
            }

            ui.add_space(4.0);

            // Runtime files check
            if self.runtime.larp_exe.is_none() {
                ui.label(RichText::new(i18n::text("launcher.larp_exe.missing")).color(STATE_ERR));
            } else {
                match self.runtime.shader_replace_dir.is_some() {
                    true => ui.label(
                        RichText::new(i18n::format(
                            "launcher.shader_replace.ready",
                            &[&self.runtime.shader_replace_count],
                        ))
                        .color(STATE_OK),
                    ),
                    false => ui.label(
                        RichText::new(i18n::text("launcher.shader_replace.missing")).color(STATE_ERR),
                    ),
                };

                if self.runtime.d3d12_core_dll.is_some() {
                    ui.label(RichText::new(i18n::text("launcher.d3d12.ready")).color(STATE_OK));
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(i18n::text("launcher.d3d12.missing")).color(STATE_WARN));
                        let btn_text = if self.d3d12_busy {
                            i18n::format("launcher.d3d12.downloading", &[&"1.620.2"])
                        } else {
                            i18n::text("launcher.d3d12.download_btn").to_owned()
                        };
                        if ui
                            .add_enabled(
                                !self.d3d12_busy,
                                egui::Button::new(RichText::new(btn_text).color(Color32::WHITE))
                                    .fill(ACCENT_BLUE),
                            )
                            .clicked()
                        {
                            self.trigger_d3d12_install(ctx);
                        }
                    });
                }
            }

            ui.add_space(4.0);

            // NVIDIA shader heap status
            let show_nv = self
                .gpu
                .as_ref()
                .is_none_or(|g| g.vendor == GpuVendor::Nvidia);
            if show_nv {
                match &self.nv_heap {
                    NvHeapStatus::Checking => {
                        ui.label(RichText::new(i18n::text("launcher.nv.checking")).color(TEXT_MUTED));
                    }
                    NvHeapStatus::NotNvidia => {
                        ui.label(
                            RichText::new(i18n::text("launcher.nv.not_nvidia")).color(TEXT_MUTED),
                        );
                    }
                    NvHeapStatus::Configured(mb) => {
                        ui.label(
                            RichText::new(i18n::format("launcher.nv.ok", &[mb])).color(STATE_OK),
                        );
                    }
                    NvHeapStatus::Default512 => {
                        let rec_mb = detect::recommend_profile(self.gpu.as_ref()).nv_heap_mb;
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(i18n::format("launcher.nv.warn_default", &[&rec_mb]))
                                    .color(STATE_WARN),
                            );
                            let btn = egui::Button::new(
                                RichText::new(i18n::format("launcher.nv.fix_btn", &[&rec_mb]))
                                    .color(Color32::BLACK)
                                    .strong(),
                            )
                            .fill(STATE_WARN);
                            if ui.add_enabled(!self.nv_busy, btn).clicked() {
                                self.trigger_nv_fix(ctx);
                            }
                        });
                    }
                    NvHeapStatus::Unknown(err) => {
                        ui.label(RichText::new(err).small().color(TEXT_MUTED));
                    }
                }
            } else {
                ui.label(RichText::new(i18n::text("launcher.nv.not_nvidia")).color(TEXT_MUTED));
            }
        });
    }

    fn draw_paths_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        card_frame(BORDER_SUBTLE).show(ui, |ui| {
            ui.label(RichText::new(i18n::text("launcher.paths.title")).size(15.0).strong());
            ui.add_space(6.0);

            // Title folder
            let game_display = self
                .cfg
                .game_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            if let Some(picked) =
                path_row(ui, i18n::text("launcher.game.label"), &game_display, None)
            {
                self.cfg.game_dir = picked;
                self.save_config();
                self.refresh_paths(ctx);
            }
            match &self.game_status {
                GameDirStatus::Unset => {
                    ui.label(RichText::new(i18n::text("launcher.game.missing")).small().color(STATE_WARN));
                }
                GameDirStatus::NoExecutable => {
                    ui.label(RichText::new(i18n::text("launcher.game.no_exe")).small().color(STATE_ERR));
                }
                GameDirStatus::ReadyManifest { title_name, title_id, .. } => {
                    ui.label(
                        RichText::new(i18n::format(
                            "launcher.game.ready_manifest",
                            &[title_name, title_id],
                        ))
                        .small()
                        .color(STATE_OK),
                    );
                }
                GameDirStatus::ReadyFallback { exe } => {
                    let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                    ui.label(
                        RichText::new(i18n::format("launcher.game.ready_fallback", &[&name]))
                            .small()
                            .color(STATE_OK),
                    );
                }
            }

            ui.add_space(6.0);

            // Save & Data folder
            let data_display = self
                .cfg
                .effective_data_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            if let Some(picked) = path_row(
                ui,
                i18n::text("launcher.data.label"),
                &data_display,
                self.cfg.data_dir.as_ref().map(|_| ()),
            ) {
                self.cfg.data_dir = picked;
                self.save_config();
                self.refresh_paths(ctx);
            }

            ui.add_space(6.0);

            // Cache folder
            let cache_display = self
                .cfg
                .effective_cache_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            if let Some(picked) = path_row(
                ui,
                i18n::text("launcher.cache.label"),
                &cache_display,
                self.cfg.cache_dir.as_ref().map(|_| ()),
            ) {
                self.cfg.cache_dir = picked;
                self.save_config();
                self.refresh_paths(ctx);
            }

            ui.horizontal(|ui| {
                let bytes_text = self
                    .cache_bytes
                    .map(actions::format_bytes)
                    .unwrap_or_else(|| "...".to_owned());
                ui.label(
                    RichText::new(i18n::format("launcher.cache.bytes", &[&bytes_text]))
                        .small()
                        .color(TEXT_MUTED),
                );
                if ui
                    .add_enabled(
                        !self.game_running && self.cfg.effective_cache_dir().is_some(),
                        egui::Button::new(i18n::text("launcher.cache.clear_btn")),
                    )
                    .clicked()
                {
                    self.show_clear_cache_modal = true;
                }
            });

            ui.add_space(6.0);

            // Optional DLSS (Streamline) & FSR folders
            let default_open = self.cfg.dlss_dir.is_some()
                || self.cfg.fsr_dir.is_some()
                || matches!(self.dlss_status, OptionalSdkStatus::Invalid)
                || matches!(self.fsr_status, OptionalSdkStatus::Invalid);

            egui::CollapsingHeader::new(i18n::text("launcher.optional.title"))
                .default_open(default_open)
                .show(ui, |ui| {
                    let dlss_display = self
                        .cfg
                        .dlss_dir
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    if let Some(picked) = path_row(
                        ui,
                        i18n::text("launcher.dlss.label"),
                        &dlss_display,
                        self.cfg.dlss_dir.as_ref().map(|_| ()),
                    ) {
                        self.cfg.dlss_dir = picked;
                        self.save_config();
                        self.refresh_paths(ctx);
                    }
                    draw_sdk_status(ui, &self.dlss_status, "launcher.dlss");

                    ui.add_space(4.0);

                    let fsr_display = self
                        .cfg
                        .fsr_dir
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    if let Some(picked) = path_row(
                        ui,
                        i18n::text("launcher.fsr.label"),
                        &fsr_display,
                        self.cfg.fsr_dir.as_ref().map(|_| ()),
                    ) {
                        self.cfg.fsr_dir = picked;
                        self.save_config();
                        self.refresh_paths(ctx);
                    }
                    draw_sdk_status(ui, &self.fsr_status, "launcher.fsr");
                });
        });
    }

    fn draw_preset_launch_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        card_frame(BORDER_SUBTLE).show(ui, |ui| {
            ui.label(RichText::new(i18n::text("launcher.preset.title")).size(15.0).strong());
            ui.add_space(6.0);

            let rec = detect::recommend_profile(self.gpu.as_ref());
            let rec_console_name = match rec.console {
                ConsoleSelection::SeriesX | ConsoleSelection::Auto => "Xbox Series X",
                ConsoleSelection::SeriesS => "Xbox Series S",
            };
            let rec_budget_label = match rec.stream_budget {
                BudgetSelection::Mb(mb) => i18n::format("launcher.budget.mb", &[&mb]),
                BudgetSelection::Default | BudgetSelection::Auto => {
                    i18n::text("launcher.budget.default").to_owned()
                }
            };

            let prev_console = self.cfg.console_mode;
            let prev_budget = self.cfg.stream_budget;
            let prev_close = self.cfg.close_on_launch;

            ui.horizontal_wrapped(|ui| {
                ui.label(i18n::text("launcher.console.label"));
                let console_text = match self.cfg.console_mode {
                    ConsoleSelection::Auto => {
                        i18n::format("launcher.console.auto", &[&rec_console_name])
                    }
                    ConsoleSelection::SeriesX => i18n::text("launcher.console.series_x").to_owned(),
                    ConsoleSelection::SeriesS => i18n::text("launcher.console.series_s").to_owned(),
                };
                egui::ComboBox::from_id_salt("console_mode")
                    .selected_text(console_text)
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.cfg.console_mode,
                            ConsoleSelection::Auto,
                            i18n::format("launcher.console.auto", &[&rec_console_name]),
                        );
                        ui.selectable_value(
                            &mut self.cfg.console_mode,
                            ConsoleSelection::SeriesX,
                            i18n::text("launcher.console.series_x"),
                        );
                        ui.selectable_value(
                            &mut self.cfg.console_mode,
                            ConsoleSelection::SeriesS,
                            i18n::text("launcher.console.series_s"),
                        );
                    });

                ui.add_space(12.0);
                ui.label(i18n::text("launcher.budget.label"));
                let budget_text = match self.cfg.stream_budget {
                    BudgetSelection::Auto => {
                        i18n::format("launcher.budget.auto", &[&rec_budget_label])
                    }
                    BudgetSelection::Default => i18n::text("launcher.budget.default").to_owned(),
                    BudgetSelection::Mb(mb) => i18n::format("launcher.budget.mb", &[&mb]),
                };
                egui::ComboBox::from_id_salt("stream_budget")
                    .selected_text(budget_text)
                    .width(200.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.cfg.stream_budget,
                            BudgetSelection::Auto,
                            i18n::format("launcher.budget.auto", &[&rec_budget_label]),
                        );
                        ui.selectable_value(
                            &mut self.cfg.stream_budget,
                            BudgetSelection::Default,
                            i18n::text("launcher.budget.default"),
                        );
                        for mb in [3000u64, 2500, 1500] {
                            ui.selectable_value(
                                &mut self.cfg.stream_budget,
                                BudgetSelection::Mb(mb),
                                i18n::format("launcher.budget.mb", &[&mb]),
                            );
                        }
                    });
            });

            if self.cfg.console_mode != prev_console || self.cfg.stream_budget != prev_budget {
                self.save_config();
            }

            ui.add_space(4.0);
            ui.label(
                RichText::new(i18n::format(
                    "launcher.recommend.hint",
                    &[&rec_console_name, &rec_budget_label],
                ))
                .small()
                .color(TEXT_MUTED),
            );
            ui.label(
                RichText::new(i18n::text("launcher.launch.hint_first_compile"))
                    .small()
                    .color(TEXT_MUTED),
            );

            ui.add_space(10.0);
            let blocker = self.launch_blocker();
            ui.horizontal(|ui| {
                ui.checkbox(
                    &mut self.cfg.close_on_launch,
                    i18n::text("launcher.close_on_launch"),
                );
                if self.cfg.close_on_launch != prev_close {
                    self.save_config();
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let can_launch = !self.game_running && blocker.is_none();
                    let label = if self.game_running {
                        i18n::text("launcher.launch.running")
                    } else {
                        i18n::text("launcher.launch.btn")
                    };
                    let btn = egui::Button::new(
                        RichText::new(label).size(15.0).strong().color(Color32::WHITE),
                    )
                    .fill(if can_launch { ACCENT_BLUE } else { BORDER_SUBTLE })
                    .min_size(Vec2::new(150.0, 36.0));
                    if ui.add_enabled(can_launch, btn).clicked() {
                        self.trigger_launch(ctx);
                    }

                    if let Some(reason) = &blocker {
                        ui.label(
                            RichText::new(i18n::format("launcher.launch.blocked", &[reason]))
                                .small()
                                .color(STATE_WARN),
                        );
                    }
                });
            });
        });
    }

    fn draw_diagnostics_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        card_frame(BORDER_SUBTLE).show(ui, |ui| {
            ui.label(RichText::new(i18n::text("launcher.diag.last_status")).size(15.0).strong());
            ui.add_space(6.0);

            match self.last_exit_code {
                None => {
                    ui.label(RichText::new(i18n::text("launcher.diag.no_run")).color(TEXT_MUTED));
                }
                Some(code) => match actions::classify_exit_code(code) {
                    ExitDiagnosis::Clean => {
                        ui.label(RichText::new(i18n::text("launcher.diag.exit_ok")).color(STATE_OK));
                    }
                    ExitDiagnosis::DeviceRemoved => {
                        ui.label(
                            RichText::new(i18n::format("launcher.diag.exit_device_removed", &[&code]))
                                .color(STATE_ERR),
                        );
                    }
                    ExitDiagnosis::AccessViolation => {
                        ui.label(
                            RichText::new(i18n::format("launcher.diag.exit_access_violation", &[&code]))
                                .color(STATE_ERR),
                        );
                    }
                    ExitDiagnosis::WaterTarget => {
                        ui.label(
                            RichText::new(i18n::format("launcher.diag.exit_water_target", &[&code]))
                                .color(STATE_ERR),
                        );
                    }
                    ExitDiagnosis::Breakpoint => {
                        ui.label(
                            RichText::new(i18n::format("launcher.diag.exit_breakpoint", &[&code]))
                                .color(STATE_ERR),
                        );
                    }
                    ExitDiagnosis::Other => {
                        let hex = actions::format_exit_hex(code);
                        ui.label(
                            RichText::new(i18n::format("launcher.diag.exit_other", &[&code, &hex]))
                                .color(STATE_ERR),
                        );
                    }
                },
            }
        });

        ui.add_space(10.0);

        card_frame(BORDER_SUBTLE).show(ui, |ui| {
            ui.label(RichText::new(i18n::text("launcher.diag.tools_title")).size(15.0).strong());
            ui.add_space(8.0);

            ui.horizontal_wrapped(|ui| {
                let can_zip = !self.zip_busy && self.runtime.larp_exe.is_some();
                if ui
                    .add_enabled(
                        can_zip,
                        egui::Button::new(
                            RichText::new(i18n::text("launcher.diag.zip_btn")).color(Color32::WHITE),
                        )
                        .fill(ACCENT_BLUE),
                    )
                    .clicked()
                {
                    self.trigger_zip_logs(ctx);
                }

                if ui.button(i18n::text("launcher.diag.open_logs")).clicked() {
                    let dir = actions::logs_folder_for(
                        self.runtime.larp_exe.as_deref(),
                        &self.launcher_dir,
                    );
                    if let Err(e) = actions::open_folder(&dir) {
                        self.zip_result = Some((false, format!("{e:#}")));
                    }
                }

                if let Some(data_dir) = self.cfg.effective_data_dir()
                    && ui.button(i18n::text("launcher.diag.open_data")).clicked()
                    && let Err(e) = actions::open_folder(&data_dir)
                {
                    self.zip_result = Some((false, format!("{e:#}")));
                }
            });

            if let Some((ok, msg)) = &self.zip_result {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(msg)
                        .small()
                        .color(if *ok { STATE_OK } else { STATE_ERR }),
                );
            }
        });
    }

    fn draw_clear_cache_modal(&mut self, ctx: &egui::Context) {
        let Some(cache_dir) = self.cfg.effective_cache_dir() else {
            self.show_clear_cache_modal = false;
            return;
        };

        egui::Window::new(i18n::text("launcher.cache.confirm_title"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_max_width(440.0);
                ui.label(i18n::format(
                    "launcher.cache.confirm_body",
                    &[&cache_dir.display().to_string()],
                ));
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui.button(i18n::text("launcher.cancel")).clicked() {
                        self.show_clear_cache_modal = false;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = egui::Button::new(
                            RichText::new(i18n::text("launcher.cache.confirm_btn"))
                                .color(Color32::WHITE),
                        )
                        .fill(STATE_ERR);
                        if ui.add(btn).clicked() {
                            self.show_clear_cache_modal = false;
                            self.trigger_clear_cache(ctx);
                        }
                    });
                });
            });
    }
}

/// Renders a labeled folder row. Returns `Some(new_value)` when the user picks or resets the path.
fn path_row(
    ui: &mut egui::Ui,
    label: &str,
    display: &str,
    can_reset: Option<()>,
) -> Option<Option<PathBuf>> {
    let mut changed = None;
    ui.horizontal(|ui| {
        ui.add_sized([155.0, 22.0], egui::Label::new(label));
        let mut buf = display.to_owned();
        let edit_width = if can_reset.is_some() { 340.0 } else { 415.0 };
        ui.add_enabled(
            false,
            egui::TextEdit::singleline(&mut buf).desired_width(edit_width),
        );
        if ui.button(i18n::text("launcher.browse")).clicked() {
            let initial = (!display.is_empty()).then(|| PathBuf::from(display));
            if let Some(picked) = actions::pick_folder(initial.as_deref()) {
                changed = Some(Some(picked));
            }
        }
        if can_reset.is_some() && ui.button(i18n::text("launcher.clear_field")).clicked() {
            changed = Some(None);
        }
    });
    changed
}

fn draw_sdk_status(ui: &mut egui::Ui, status: &OptionalSdkStatus, prefix: &str) {
    match status {
        OptionalSdkStatus::Unconfigured => {
            ui.label(
                RichText::new(i18n::text(&format!("{prefix}.status_none")))
                    .small()
                    .color(TEXT_MUTED),
            );
        }
        OptionalSdkStatus::AutoDetected(path) => {
            ui.label(
                RichText::new(i18n::format(
                    &format!("{prefix}.status_auto"),
                    &[&path.display().to_string()],
                ))
                .small()
                .color(STATE_OK),
            );
        }
        OptionalSdkStatus::Ready(path) => {
            ui.label(
                RichText::new(i18n::format(
                    &format!("{prefix}.status_ready"),
                    &[&path.display().to_string()],
                ))
                .small()
                .color(STATE_OK),
            );
        }
        OptionalSdkStatus::Invalid => {
            ui.label(
                RichText::new(i18n::text(&format!("{prefix}.status_invalid")))
                    .small()
                    .color(STATE_ERR),
            );
        }
    }
}

fn card_frame(border: Color32) -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::same(12))
}

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_CANVAS;
    visuals.window_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(36, 42, 54);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(48, 56, 72);
    visuals.widgets.active.bg_fill = ACCENT_BLUE;
    visuals.selection.bg_fill = ACCENT_BLUE;
    ctx.set_visuals(visuals);
}
