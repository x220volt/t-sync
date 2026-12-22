use crate::config::{
    get_app_data_dir, get_log_path, SyncConfig, SyncMode, TimeSource, TimezoneMode, APP_NAME,
    APP_VERSION,
};
use crate::logger::AppLogger;
use crate::nmea_client::list_available_com_ports;
use crate::sync_engine::{
    is_in_blackout_window, is_in_hourly_blackout, run_sync_once, SyncResult, SyncStatus,
};
use crate::tray::{TrayColor, TrayController};
use crate::win_time::{
    check_w32time_running, find_window_by_title, hide_window, is_admin, is_autostart_registered,
    open_folder_in_explorer, post_close_window, register_autostart, relaunch_as_admin,
    show_and_focus_window, unregister_autostart,
};
use chrono::{Local, Timelike, Utc};
use eframe::egui::{self, Color32, Margin, RichText, Rounding, Stroke, Vec2, ViewportCommand};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tray_icon::menu::MenuEvent;
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Dashboard,
    Settings,
    Logs,
}

// Cohesive light Windows-style palette
const BG_APP: Color32 = Color32::from_rgb(241, 245, 249);      // #F1F5F9
const BG_CARD: Color32 = Color32::from_rgb(255, 255, 255);     // #FFFFFF
const BORDER_CARD: Color32 = Color32::from_rgb(203, 213, 225); // #CBD5E1
const TEXT_MAIN: Color32 = Color32::from_rgb(15, 23, 42);      // #0F172A
const TEXT_MUTED: Color32 = Color32::from_rgb(100, 116, 139);  // #64748B
const CLR_GREEN: Color32 = Color32::from_rgb(5, 150, 105);     // #059669
const CLR_AMBER: Color32 = Color32::from_rgb(217, 119, 6);     // #D97706
const CLR_RED: Color32 = Color32::from_rgb(220, 38, 38);       // #DC2626
const CLR_BLUE: Color32 = Color32::from_rgb(37, 99, 235);      // #2563EB

pub struct SharedState {
    pub config: SyncConfig,
    pub sync_in_progress: bool,
    pub seconds_until_next: u32,
    pub consecutive_errors: u32,
    pub last_result: Option<SyncResult>,
    pub history: Vec<SyncResult>,
    pub really_quit: bool,
}

pub struct TSyncApp {
    shared: Arc<Mutex<SharedState>>,
    hwnd: Arc<AtomicIsize>,
    window_title: String,
    logger: AppLogger,
    tray: Option<TrayController>,
    active_tab: ActiveTab,

    admin: bool,
    w32time_running: Option<bool>,
    autostart_registered: bool,

    edit_cfg: SyncConfig,
    edit_interval_str: String,
    edit_port_str: String,
    edit_timeout_str: String,
    edit_rollover_weeks_str: String,
    edit_manual_offset_str: String,
    edit_max_offset_str: String,
    edit_min_offset_str: String,
    edit_max_rtt_str: String,
    edit_tz_hour: i32,
    edit_tz_min: i32,
    edit_nmea_baud_str: String,
    edit_nmea_tcp_port_str: String,
    edit_nmea_udp_port_str: String,
    available_com_ports: Vec<String>,

    notice_msg: Option<(String, bool, Instant)>,
    show_blackout_confirm: bool,

    log_size_bytes: u64,
    log_text: String,
    last_log_refresh: Instant,
    initial_hide_done: bool,
    start_show: bool,
}

impl TSyncApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        config: SyncConfig,
        logger: AppLogger,
        start_show: bool,
    ) -> Self {
        install_korean_font(&cc.egui_ctx);
        apply_clean_light_theme(&cc.egui_ctx);

        let tray = match TrayController::new(config.auto_sync_enabled) {
            Ok(t) => Some(t),
            Err(e) => {
                logger.error(&e);
                None
            }
        };

        let seconds_until_next = config.sync_interval_sec;
        let window_title = format!("{APP_NAME} v{APP_VERSION} - GPS NTP 시간 동기화");
        let hwnd = Arc::new(AtomicIsize::new(find_window_by_title(&window_title)));
        let shared = Arc::new(Mutex::new(SharedState {
            config: config.clone(),
            sync_in_progress: false,
            seconds_until_next,
            consecutive_errors: 0,
            last_result: None,
            history: Vec::new(),
            really_quit: false,
        }));

        // Background scheduler & tray event watcher thread
        let bg_shared = Arc::clone(&shared);
        let bg_hwnd = Arc::clone(&hwnd);
        let bg_logger = logger.clone();
        let bg_ctx = cc.egui_ctx.clone();
        let menu_ids = tray.as_ref().map(|t| {
            (
                t.id_open.clone(),
                t.id_measure.clone(),
                t.id_sync.clone(),
                t.id_auto.clone(),
                t.id_quit.clone(),
            )
        });

        std::thread::spawn(move || {
            let mut last_sec = Instant::now();
            loop {
                std::thread::sleep(Duration::from_millis(60));

                // 1. TrayIcon clicks -> show & focus directly via Win32 HWND
                while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                    | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    } = ev
                    {
                        let h = bg_hwnd.load(Ordering::Relaxed);
                        show_and_focus_window(h);
                        bg_ctx.request_repaint();
                    }
                }

                // 2. Tray Menu events -> handle directly so they work even while hidden
                if let Some((ref id_open, ref id_measure, ref id_sync, ref id_auto, ref id_quit)) =
                    menu_ids
                {
                    while let Ok(ev) = MenuEvent::receiver().try_recv() {
                        if ev.id == *id_open {
                            let h = bg_hwnd.load(Ordering::Relaxed);
                            show_and_focus_window(h);
                            bg_ctx.request_repaint();
                        } else if ev.id == *id_measure {
                            let cfg_opt = bg_shared.lock().ok().and_then(|mut st| {
                                if st.sync_in_progress {
                                    None
                                } else {
                                    st.sync_in_progress = true;
                                    Some(st.config.clone())
                                }
                            });
                            if let Some(cfg_snap) = cfg_opt {
                                spawn_sync_worker(
                                    Arc::clone(&bg_shared),
                                    bg_logger.clone(),
                                    bg_ctx.clone(),
                                    cfg_snap,
                                    true,
                                    true,
                                );
                            }
                        } else if ev.id == *id_sync {
                            let cfg_opt = bg_shared.lock().ok().and_then(|mut st| {
                                if st.sync_in_progress {
                                    None
                                } else {
                                    st.sync_in_progress = true;
                                    Some(st.config.clone())
                                }
                            });
                            if let Some(cfg_snap) = cfg_opt {
                                spawn_sync_worker(
                                    Arc::clone(&bg_shared),
                                    bg_logger.clone(),
                                    bg_ctx.clone(),
                                    cfg_snap,
                                    false,
                                    false,
                                );
                            }
                        } else if ev.id == *id_auto {
                            if let Ok(mut st) = bg_shared.lock() {
                                st.config.auto_sync_enabled = !st.config.auto_sync_enabled;
                                if st.config.auto_sync_enabled {
                                    st.seconds_until_next = st.config.sync_interval_sec;
                                }
                                let _ = st.config.save();
                            }
                            bg_ctx.request_repaint();
                        } else if ev.id == *id_quit {
                            if let Ok(mut st) = bg_shared.lock() {
                                st.really_quit = true;
                            }
                            let h = bg_hwnd.load(Ordering::Relaxed);
                            post_close_window(h);
                            std::thread::sleep(Duration::from_millis(120));
                            std::process::exit(0);
                        }
                    }
                }

                // 3. 1-second auto-sync countdown (works even when hidden in tray)
                if last_sec.elapsed() >= Duration::from_secs(1) {
                    last_sec = Instant::now();
                    let trigger_cfg = bg_shared.lock().ok().and_then(|mut st| {
                        if st.really_quit {
                            return None;
                        }
                        if st.config.auto_sync_enabled && !st.sync_in_progress {
                            if st.seconds_until_next <= 1 {
                                st.seconds_until_next = st.config.sync_interval_sec;
                                st.sync_in_progress = true;
                                Some(st.config.clone())
                            } else {
                                st.seconds_until_next -= 1;
                                None
                            }
                        } else {
                            None
                        }
                    });

                    if let Some(cfg_snap) = trigger_cfg {
                        spawn_sync_worker(
                            Arc::clone(&bg_shared),
                            bg_logger.clone(),
                            bg_ctx.clone(),
                            cfg_snap,
                            false,
                            false,
                        );
                    }
                    bg_ctx.request_repaint();
                }
            }
        });

        let (log_size_bytes, log_text) = logger.read_tail_lines(300);
        let tz_h = config.timezone_offset_min / 60;
        let tz_m = (config.timezone_offset_min.abs()) % 60;

        let app = Self {
            shared,
            hwnd,
            window_title,
            logger,
            tray,
            active_tab: ActiveTab::Dashboard,
            admin: is_admin(),
            w32time_running: check_w32time_running(),
            autostart_registered: is_autostart_registered(),
            edit_interval_str: config.sync_interval_sec.to_string(),
            edit_port_str: config.ntp_port.to_string(),
            edit_timeout_str: format!("{:.1}", config.timeout_sec),
            edit_rollover_weeks_str: config.rollover_weeks.to_string(),
            edit_manual_offset_str: format!("{:.1}", config.manual_offset_ms),
            edit_max_offset_str: format!("{:.0}", config.max_offset_ms),
            edit_min_offset_str: format!("{:.1}", config.min_offset_ms),
            edit_max_rtt_str: format!("{:.0}", config.max_rtt_ms),
            edit_tz_hour: tz_h,
            edit_tz_min: tz_m,
            edit_nmea_baud_str: config.nmea_baud_rate.to_string(),
            edit_nmea_tcp_port_str: config.nmea_tcp_port.to_string(),
            edit_nmea_udp_port_str: config.nmea_udp_port.to_string(),
            available_com_ports: list_available_com_ports(),
            edit_cfg: config,
            notice_msg: None,
            show_blackout_confirm: false,
            log_size_bytes,
            log_text,
            last_log_refresh: Instant::now(),
            initial_hide_done: false,
            start_show,
        };
        app.sync_tray_visuals();
        app
    }

    fn trigger_sync(&mut self, ctx: &egui::Context, force_dry_run: bool, ignore_blackout: bool) {
        let cfg_snap = {
            let Ok(mut st) = self.shared.lock() else {
                return;
            };
            if st.sync_in_progress {
                return;
            }
            st.sync_in_progress = true;
            st.config.clone()
        };
        spawn_sync_worker(
            Arc::clone(&self.shared),
            self.logger.clone(),
            ctx.clone(),
            cfg_snap,
            force_dry_run,
            ignore_blackout,
        );
    }

    fn toggle_auto_sync(&mut self) {
        if let Ok(mut st) = self.shared.lock() {
            st.config.auto_sync_enabled = !st.config.auto_sync_enabled;
            if st.config.auto_sync_enabled {
                st.seconds_until_next = st.config.sync_interval_sec;
            }
            let _ = st.config.save();
            self.edit_cfg.auto_sync_enabled = st.config.auto_sync_enabled;
        }
        self.sync_tray_visuals();
    }

    fn sync_tray_visuals(&self) {
        let Some(tray) = &self.tray else {
            return;
        };
        let Ok(st) = self.shared.lock() else {
            return;
        };

        let (color, tooltip, status_text) = if let Some(ref res) = st.last_result {
            let c = match res.status {
                SyncStatus::Synced | SyncStatus::SkippedDeadband => {
                    if st.config.auto_sync_enabled {
                        if st.config.dry_run {
                            TrayColor::Warn
                        } else {
                            TrayColor::Ok
                        }
                    } else {
                        TrayColor::Off
                    }
                }
                SyncStatus::DryRun | SyncStatus::SkippedBlackout => TrayColor::Warn,
                _ => TrayColor::Error,
            };
            let off = res
                .effective_offset_ms
                .map(|v| format!("{v:+.1}ms"))
                .unwrap_or_else(|| "-".to_string());
            let short = format!("{} ({off})", res.status.as_str());
            let tip = if st.config.auto_sync_enabled && st.config.dry_run {
                format!("{APP_NAME} [Dry-Run] | {short}\n{}", res.message)
            } else {
                format!("{APP_NAME} | {short}\n{}", res.message)
            };
            (c, tip, format!("상태: {short}"))
        } else if st.config.auto_sync_enabled {
            if st.config.dry_run {
                (
                    TrayColor::Warn,
                    format!("{APP_NAME} | 자동 측정 실행 중 [Dry-Run]"),
                    "상태: 자동 측정 [Dry-Run]".to_string(),
                )
            } else {
                (
                    TrayColor::Ok,
                    format!("{APP_NAME} | 자동 동기화 실행 중"),
                    "상태: 자동 동기화 실행 중".to_string(),
                )
            }
        } else {
            (
                TrayColor::Off,
                format!("{APP_NAME} | 자동 동기화 꺼짐 (수동 모드)"),
                "상태: 꺼짐 (수동 모드)".to_string(),
            )
        };

        tray.update(color, &tooltip, &status_text, st.config.auto_sync_enabled);
    }

    fn save_settings(&mut self) {
        if let Ok(v) = self.edit_port_str.trim().parse::<u16>() {
            self.edit_cfg.ntp_port = v;
        }
        if let Ok(v) = self.edit_timeout_str.trim().parse::<f64>() {
            self.edit_cfg.timeout_sec = v;
        }
        if let Ok(v) = self.edit_interval_str.trim().parse::<u32>() {
            self.edit_cfg.sync_interval_sec = v;
        }
        if let Ok(v) = self.edit_rollover_weeks_str.trim().parse::<i32>() {
            self.edit_cfg.rollover_weeks = v;
        }
        if let Ok(v) = self.edit_manual_offset_str.trim().parse::<f64>() {
            self.edit_cfg.manual_offset_ms = v;
        }
        if let Ok(v) = self.edit_max_offset_str.trim().parse::<f64>() {
            self.edit_cfg.max_offset_ms = v;
        }
        if let Ok(v) = self.edit_min_offset_str.trim().parse::<f64>() {
            self.edit_cfg.min_offset_ms = v;
        }
        if let Ok(v) = self.edit_max_rtt_str.trim().parse::<f64>() {
            self.edit_cfg.max_rtt_ms = v;
        }
        if let Ok(v) = self.edit_nmea_baud_str.trim().parse::<u32>() {
            self.edit_cfg.nmea_baud_rate = v;
        }
        if let Ok(v) = self.edit_nmea_tcp_port_str.trim().parse::<u16>() {
            self.edit_cfg.nmea_tcp_port = v;
        }
        if let Ok(v) = self.edit_nmea_udp_port_str.trim().parse::<u16>() {
            self.edit_cfg.nmea_udp_port = v;
        }
        let tz_sign = if self.edit_tz_hour < 0 { -1 } else { 1 };
        self.edit_cfg.timezone_offset_min =
            (self.edit_tz_hour * 60) + (tz_sign * self.edit_tz_min.abs());

        let live_auto = self
            .shared
            .lock()
            .map(|st| st.config.auto_sync_enabled)
            .unwrap_or(false);
        self.edit_cfg.auto_sync_enabled = live_auto;
        self.edit_cfg.validate();

        self.edit_port_str = self.edit_cfg.ntp_port.to_string();
        self.edit_timeout_str = format!("{:.1}", self.edit_cfg.timeout_sec);
        self.edit_interval_str = self.edit_cfg.sync_interval_sec.to_string();
        self.edit_rollover_weeks_str = self.edit_cfg.rollover_weeks.to_string();
        self.edit_manual_offset_str = format!("{:.1}", self.edit_cfg.manual_offset_ms);
        self.edit_max_offset_str = format!("{:.0}", self.edit_cfg.max_offset_ms);
        self.edit_min_offset_str = format!("{:.1}", self.edit_cfg.min_offset_ms);
        self.edit_max_rtt_str = format!("{:.0}", self.edit_cfg.max_rtt_ms);
        self.edit_nmea_baud_str = self.edit_cfg.nmea_baud_rate.to_string();
        self.edit_nmea_tcp_port_str = self.edit_cfg.nmea_tcp_port.to_string();
        self.edit_nmea_udp_port_str = self.edit_cfg.nmea_udp_port.to_string();

        match self.edit_cfg.save() {
            Ok(()) => {
                if let Ok(mut st) = self.shared.lock() {
                    let old_interval = st.config.sync_interval_sec;
                    st.config = self.edit_cfg.clone();
                    if st.config.sync_interval_sec != old_interval {
                        st.seconds_until_next = st.config.sync_interval_sec;
                    }
                }
                self.logger
                    .reconfigure(self.edit_cfg.log_max_mb, self.edit_cfg.log_backup_count);
                self.logger.info(&format!(
                    "Settings saved: source={} mode={:?} rollover_weeks={} interval={}s dry_run={}",
                    self.edit_cfg.source_summary(),
                    self.edit_cfg.sync_mode,
                    self.edit_cfg.rollover_weeks,
                    self.edit_cfg.sync_interval_sec,
                    self.edit_cfg.dry_run,
                ));
                self.sync_tray_visuals();
                self.notice_msg = Some(("설정이 저장되고 즉시 적용되었습니다.".to_string(), false, Instant::now()));
            }
            Err(e) => {
                self.notice_msg = Some((e, true, Instant::now()));
            }
        }
    }
}

struct SyncProgressGuard {
    shared: Arc<Mutex<SharedState>>,
    ctx: egui::Context,
}

impl Drop for SyncProgressGuard {
    fn drop(&mut self) {
        if let Ok(mut st) = self.shared.lock() {
            st.sync_in_progress = false;
        }
        self.ctx.request_repaint();
    }
}

fn retry_backoff_secs(consecutive_errors: u32, normal_interval: u32) -> u32 {
    let retry = match consecutive_errors {
        0 => normal_interval,
        1 => 10,
        2 => 20,
        3 => 30,
        _ => 60,
    };
    retry.min(normal_interval).max(5)
}

fn spawn_sync_worker(
    shared: Arc<Mutex<SharedState>>,
    logger: AppLogger,
    ctx: egui::Context,
    cfg: SyncConfig,
    force_dry_run: bool,
    ignore_blackout: bool,
) {
    std::thread::spawn(move || {
        // Drop guard guarantees sync_in_progress is ALWAYS cleared even if worker panics
        let _guard = SyncProgressGuard {
            shared: Arc::clone(&shared),
            ctx: ctx.clone(),
        };

        let res = run_sync_once(&cfg, force_dry_run, ignore_blackout, Some(&logger));
        if let Ok(mut st) = shared.lock() {
            if res.status == SyncStatus::Error {
                st.consecutive_errors = st.consecutive_errors.saturating_add(1);
                if st.config.auto_sync_enabled && !force_dry_run {
                    let retry_sec = retry_backoff_secs(st.consecutive_errors, st.config.sync_interval_sec);
                    st.seconds_until_next = retry_sec;
                    logger.warn(&format!(
                        "[RETRY] 네트워크/오류 감지 (연속 {}회) - {}초 후 자동 재시도 예정",
                        st.consecutive_errors, retry_sec
                    ));
                }
            } else {
                if st.consecutive_errors > 0 {
                    logger.info(&format!(
                        "[RECOVERED] 네트워크 복구 후 정상 동작 재개 (이전 연속 오류 {}회 해소)",
                        st.consecutive_errors
                    ));
                }
                st.consecutive_errors = 0;
            }
            st.sync_in_progress = false;
            st.last_result = Some(res.clone());
            st.history.insert(0, res);
            st.history.truncate(100);
        }
        ctx.request_repaint();
    });
}

fn install_korean_font(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\malgun.ttf",
        r"C:\Windows\Fonts\gulim.ttc",
        r"C:\Windows\Fonts\batang.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("korean".to_owned(), egui::FontData::from_owned(bytes));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "korean".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("korean".to_owned());
            ctx.set_fonts(fonts);
            break;
        }
    }
}

fn apply_clean_light_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = BG_APP;
    visuals.window_fill = BG_CARD;
    visuals.extreme_bg_color = BG_CARD;
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_MAIN);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_CARD);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(248, 250, 252);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_CARD);
    visuals.widgets.inactive.rounding = Rounding::same(5.0);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(226, 232, 240);
    visuals.widgets.hovered.rounding = Rounding::same(5.0);
    visuals.widgets.active.rounding = Rounding::same(5.0);
    visuals.selection.bg_fill = Color32::from_rgb(219, 234, 254);
    visuals.selection.stroke = Stroke::new(1.0_f32, CLR_BLUE);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.window_margin = Margin::same(12.0);
    ctx.set_style(style);
}

fn format_ms_human(ms: f64, show_sign: bool) -> String {
    let sign = if show_sign && ms > 0.0 {
        "+"
    } else if ms < 0.0 {
        "-"
    } else {
        ""
    };
    let abs_ms = ms.abs();
    let total_sec = abs_ms / 1000.0;
    if total_sec < 60.0 {
        if (total_sec - total_sec.round()).abs() < 0.005 {
            format!("{sign}{:.1}초", total_sec)
        } else {
            format!("{sign}{:.2}초", total_sec)
        }
    } else if total_sec < 3600.0 {
        let mins = (total_sec / 60.0).floor() as u64;
        let secs = total_sec - (mins as f64 * 60.0);
        if secs < 0.05 {
            format!("{sign}{mins}분")
        } else {
            format!("{sign}{mins}분 {:.0}초", secs)
        }
    } else {
        let hours = (total_sec / 3600.0).floor() as u64;
        let rem = total_sec - (hours as f64 * 3600.0);
        let mins = (rem / 60.0).floor() as u64;
        if mins == 0 {
            format!("{sign}{hours}시간")
        } else {
            format!("{sign}{hours}시간 {mins}분")
        }
    }
}

fn card_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_CARD))
        .rounding(Rounding::same(8.0))
        .inner_margin(Margin::symmetric(14.0, 12.0))
}

fn full_width_card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    card_frame().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        add_contents(ui);
    });
}

impl eframe::App for TSyncApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.hwnd.load(Ordering::Relaxed) == 0 {
            let h = find_window_by_title(&self.window_title);
            if h != 0 {
                self.hwnd.store(h, Ordering::Relaxed);
            }
        }

        if !self.initial_hide_done {
            self.initial_hide_done = true;
            if self.edit_cfg.start_minimized || !self.start_show {
                let h = self.hwnd.load(Ordering::Relaxed);
                if h != 0 {
                    hide_window(h);
                } else {
                    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                }
            }
        }

        if ctx.input(|i| i.viewport().close_requested()) {
            let should_quit = self.shared.lock().map(|st| st.really_quit).unwrap_or(false);
            if !should_quit {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                let h = self.hwnd.load(Ordering::Relaxed);
                if h != 0 {
                    hide_window(h);
                } else {
                    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                }
            }
        }

        self.sync_tray_visuals();
        ctx.request_repaint_after(Duration::from_millis(200));

        // Top Navigation Bar
        egui::TopBottomPanel::top("top_nav")
            .frame(
                egui::Frame::none()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0_f32, BORDER_CARD))
                    .inner_margin(Margin::symmetric(14.0, 8.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    for (tab, label) in [
                        (ActiveTab::Dashboard, "  대시보드  "),
                        (ActiveTab::Settings, "  설정  "),
                        (ActiveTab::Logs, "  로그  "),
                    ] {
                        let selected = self.active_tab == tab;
                        let btn = egui::Button::new(
                            RichText::new(label).size(13.5).strong().color(if selected {
                                Color32::WHITE
                            } else {
                                TEXT_MAIN
                            }),
                        )
                        .fill(if selected { CLR_BLUE } else { Color32::TRANSPARENT })
                        .stroke(if selected {
                            Stroke::NONE
                        } else {
                            Stroke::new(1.0_f32, BORDER_CARD)
                        })
                        .rounding(Rounding::same(6.0));
                        if ui.add(btn).clicked() {
                            if self.active_tab != tab {
                                self.notice_msg = None;
                            }
                            self.active_tab = tab;
                            if tab == ActiveTab::Logs {
                                let (sz, txt) = self.logger.read_tail_lines(300);
                                self.log_size_bytes = sz;
                                self.log_text = txt;
                                self.last_log_refresh = Instant::now();
                            }
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{APP_NAME} v{APP_VERSION}"))
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                    });
                });
            });

        // Auto-expire notice banner after 4 seconds
        if let Some((_, _, shown_at)) = &self.notice_msg {
            if shown_at.elapsed() >= Duration::from_secs(4) {
                self.notice_msg = None;
            }
        }

        // Fixed Bottom Save Bar when on Settings tab
        if self.active_tab == ActiveTab::Settings {
            egui::TopBottomPanel::bottom("settings_footer")
                .frame(
                    egui::Frame::none()
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0_f32, BORDER_CARD))
                        .inner_margin(Margin::symmetric(14.0, 10.0)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if let Some((ref msg, is_err, _)) = self.notice_msg {
                            let color = if is_err { CLR_RED } else { CLR_GREEN };
                            ui.label(RichText::new(msg).strong().color(color));
                        } else {
                            ui.label(
                                RichText::new("변경 사항은 '설정 저장 및 적용'을 눌러야 반영됩니다.")
                                    .size(12.0)
                                    .color(TEXT_MUTED),
                            );
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let save_btn = egui::Button::new(
                                RichText::new("  설정 저장 및 적용  ")
                                    .size(13.5)
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(CLR_BLUE)
                            .rounding(Rounding::same(6.0))
                            .min_size(Vec2::new(150.0, 32.0));
                            if ui.add(save_btn).clicked() {
                                self.save_settings();
                            }
                        });
                    });
                });
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG_APP).inner_margin(Margin::same(12.0)))
            .show(ctx, |ui| match self.active_tab {
                ActiveTab::Dashboard => self.render_dashboard(ui, ctx),
                ActiveTab::Settings => self.render_settings(ui),
                ActiveTab::Logs => self.render_logs(ui),
            });

        // Blackout confirmation modal
        if self.show_blackout_confirm {
            egui::Window::new("제외 시간대 확인")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    let reason = self
                        .shared
                        .lock()
                        .map(|st| {
                            let ref_now = Utc::now().with_timezone(&st.config.resolved_fixed_offset());
                            let tz_lbl = st.config.timezone_label();
                            if st.config.blackout_enabled
                                && is_in_blackout_window(
                                    ref_now.hour(),
                                    st.config.blackout_start_hour,
                                    st.config.blackout_end_hour,
                                )
                            {
                                format!(
                                    "현재 기준 시각({}, {})은 자정 제외 시간대({:02}:00~{:02}:00)입니다.",
                                    ref_now.format("%H:%M"),
                                    tz_lbl,
                                    st.config.blackout_start_hour,
                                    st.config.blackout_end_hour
                                )
                            } else {
                                format!(
                                    "현재 기준 시각({}, {})은 정시 전후 제외 구간(정시 전 {}분 ~ 정시 후 {}분)입니다.",
                                    ref_now.format("%H:%M"),
                                    tz_lbl,
                                    st.config.hourly_blackout_before_min,
                                    st.config.hourly_blackout_after_min
                                )
                            }
                        })
                        .unwrap_or_else(|_| "현재 제외 시간대입니다.".to_string());
                    ui.label(reason);
                    ui.label("무시하고 지금 강제 동기화를 진행할까요?");
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("예 (강제 실행)").clicked() {
                            self.show_blackout_confirm = false;
                            self.trigger_sync(ctx, false, true);
                        }
                        if ui.button("취소").clicked() {
                            self.show_blackout_confirm = false;
                        }
                    });
                });
        }
    }
}

impl TSyncApp {
    fn render_dashboard(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (cfg, in_progress, sec_left, consec_err, last_res, history) = {
            let Ok(st) = self.shared.lock() else {
                return;
            };
            (
                st.config.clone(),
                st.sync_in_progress,
                st.seconds_until_next,
                st.consecutive_errors,
                st.last_result.clone(),
                st.history.clone(),
            )
        };

        // 1. Top System Status Strip
        ui.horizontal(|ui| {
            if self.admin {
                ui.label(RichText::new("● 관리자 권한").strong().color(CLR_GREEN));
            } else {
                ui.label(RichText::new("● 일반 사용자 (시간 변경 불가)").strong().color(CLR_RED));
                if ui.button("관리자 권한으로 재시작").clicked() && relaunch_as_admin() {
                    if let Ok(mut st) = self.shared.lock() {
                        st.really_quit = true;
                    }
                    self.tray = None;
                    std::process::exit(0);
                }
            }

            ui.separator();
            if cfg.dry_run {
                ui.label(
                    RichText::new(format!("⚠ DRY-RUN (측정만) | {}", cfg.sync_mode.label_ko()))
                        .strong()
                        .color(CLR_AMBER),
                );
            } else {
                ui.label(
                    RichText::new(format!("실시간 적용 | {}", cfg.sync_mode.label_ko()))
                        .strong()
                        .color(CLR_BLUE),
                );
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                match self.w32time_running {
                    Some(true) => ui.label(
                        RichText::new("주의: w32time 실행 중").size(12.0).color(CLR_AMBER),
                    ),
                    Some(false) => {
                        ui.label(RichText::new("w32time 중지됨").size(12.0).color(TEXT_MUTED))
                    }
                    None => ui.label(RichText::new("w32time 확인 불가").size(12.0).color(TEXT_MUTED)),
                };
            });
        });

        ui.add_space(6.0);

        // 2. Main Measurement & Clock Card (Full Width)
        full_width_card(ui, |ui| {
            ui.horizontal(|ui| {
                // Left column: Clocks & Details
                ui.vertical(|ui| {
                    ui.set_min_width(470.0);
                    egui::Grid::new("dash_info_grid")
                        .num_columns(2)
                        .min_col_width(155.0)
                        .spacing([12.0, 5.0])
                        .show(ui, |ui| {
                            let now_utc = Utc::now();
                            let now_ref = now_utc.with_timezone(&cfg.resolved_fixed_offset());

                            ui.label(RichText::new("시간 소스").color(TEXT_MUTED));
                            ui.label(RichText::new(cfg.source_summary()).strong());
                            ui.end_row();

                            ui.label(RichText::new(format!("기준 시각 ({})", cfg.timezone_label())).color(TEXT_MUTED));
                            ui.monospace(now_ref.format("%Y-%m-%d %H:%M:%S%.3f").to_string());
                            ui.end_row();

                            ui.label(RichText::new("Windows 시각 (UTC)").color(TEXT_MUTED));
                            ui.monospace(format!("{} UTC", now_utc.format("%Y-%m-%d %H:%M:%S%.3f")));
                            ui.end_row();

                            ui.label(RichText::new("수신 원본 시각 (UTC)").color(TEXT_MUTED));
                            let raw_str = last_res
                                .as_ref()
                                .and_then(|r| r.raw_server_utc)
                                .map(|dt| format!("{} UTC", dt.format("%Y-%m-%d %H:%M:%S%.3f")))
                                .unwrap_or_else(|| "-".to_string());
                            ui.monospace(raw_str);
                            ui.end_row();

                            ui.label(RichText::new("보정 적용 시각 (UTC)").color(TEXT_MUTED));
                            let corr_str = last_res
                                .as_ref()
                                .and_then(|r| r.corrected_server_utc)
                                .map(|dt| format!("{} UTC", dt.format("%Y-%m-%d %H:%M:%S%.3f")))
                                .unwrap_or_else(|| "-".to_string());
                            ui.monospace(corr_str);
                            ui.end_row();

                            ui.label(RichText::new("네트워크 / 메타").color(TEXT_MUTED));
                            if let Some(ref r) = last_res {
                                if cfg.time_source == TimeSource::Ntp {
                                    if let Some(rtt) = r.rtt_ms {
                                        ui.label(format!(
                                            "RTT {:.2} ms  |  Stratum {}  |  LI {}",
                                            rtt,
                                            r.stratum.unwrap_or(0),
                                            r.leap_indicator.unwrap_or(0)
                                        ));
                                    } else {
                                        ui.label("-");
                                    }
                                } else if let Some(ref detail) = r.source_detail {
                                    let fix_lbl = if r.leap_indicator == Some(0) { "Fix 정상" } else { "Fix 무효" };
                                    ui.label(format!("{detail}  |  {fix_lbl}"));
                                } else {
                                    ui.label("-");
                                }
                            } else {
                                ui.label("-");
                            }
                            ui.end_row();
                        });
                });

                ui.separator();

                // Right column: Big Offset Readout & Countdown
                ui.vertical_centered(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.add_space(6.0);
                    ui.label(RichText::new("GPS - Windows 오차").size(12.5).color(TEXT_MUTED));
                    ui.add_space(4.0);

                    if let Some(off) = last_res.as_ref().and_then(|r| r.effective_offset_ms) {
                        let color = if off.abs() > cfg.max_offset_ms {
                            CLR_RED
                        } else if off.abs() >= cfg.min_offset_ms {
                            CLR_AMBER
                        } else {
                            CLR_GREEN
                        };
                        ui.label(RichText::new(format!("{off:+.2} ms")).size(24.0).strong().color(color));
                    } else {
                        ui.label(RichText::new("측정 대기 중").size(18.0).strong().color(TEXT_MUTED));
                    }

                    ui.add_space(10.0);
                    ui.label(RichText::new("다음 자동 동기화").size(12.0).color(TEXT_MUTED));
                    if !cfg.auto_sync_enabled {
                        ui.label(RichText::new("꺼짐 (수동 모드)").strong().color(TEXT_MUTED));
                    } else if in_progress {
                        ui.label(RichText::new("동기화 진행 중...").strong().color(CLR_BLUE));
                    } else if consec_err > 0 {
                        ui.label(
                            RichText::new(format!("복구 재시도 ({sec_left}초 후, 오류 {consec_err}회)"))
                                .strong()
                                .color(CLR_RED),
                        );
                    } else if cfg.dry_run {
                        ui.label(
                            RichText::new(format!("실행 중 [Dry-Run] ({sec_left}초 후)"))
                                .strong()
                                .color(CLR_AMBER),
                        );
                    } else {
                        ui.label(
                            RichText::new(format!("실행 중 ({sec_left}초 후)"))
                                .strong()
                                .color(CLR_GREEN),
                        );
                    }
                });
            });

            ui.add_space(6.0);
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("최근 상태:").strong().color(TEXT_MUTED));
                if in_progress {
                    ui.label(RichText::new("NTP 서버 조회 중...").color(CLR_BLUE));
                } else if let Some(ref r) = last_res {
                    let st_color = match r.status {
                        SyncStatus::Synced | SyncStatus::SkippedDeadband => CLR_GREEN,
                        SyncStatus::DryRun | SyncStatus::SkippedBlackout => CLR_AMBER,
                        _ => CLR_RED,
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("[{}] {}", r.status.as_str(), r.message)).color(st_color),
                        )
                        .wrap(),
                    );
                } else {
                    ui.label("대기 중");
                }
            });
        });

        ui.add_space(8.0);

        // 3. Action Buttons Bar (Equal-height clean buttons)
        ui.horizontal(|ui| {
            let btn_h = 34.0;
            let avail = ui.available_width();
            let w_measure = (avail - 16.0) * 0.30;
            let w_sync = (avail - 16.0) * 0.30;
            let w_auto = (avail - 16.0) * 0.40;

            ui.add_enabled_ui(!in_progress, |ui| {
                if ui
                    .add_sized([w_measure, btn_h], egui::Button::new("지금 측정 (시간 변경 안 함)"))
                    .clicked()
                {
                    self.trigger_sync(ctx, true, true);
                }

                let sync_label = if cfg.dry_run {
                    "지금 즉시 동기화 (Dry-Run)"
                } else {
                    "지금 즉시 동기화"
                };
                if ui
                    .add_sized([w_sync, btn_h], egui::Button::new(sync_label))
                    .clicked()
                {
                    let ref_now = Utc::now().with_timezone(&cfg.resolved_fixed_offset());
                    let in_daily = cfg.blackout_enabled
                        && is_in_blackout_window(
                            ref_now.hour(),
                            cfg.blackout_start_hour,
                            cfg.blackout_end_hour,
                        );
                    let in_hourly = cfg.hourly_blackout_enabled
                        && is_in_hourly_blackout(
                            ref_now.minute(),
                            cfg.hourly_blackout_before_min,
                            cfg.hourly_blackout_after_min,
                        );
                    if in_daily || in_hourly {
                        self.show_blackout_confirm = true;
                    } else {
                        self.trigger_sync(ctx, false, false);
                    }
                }
            });

            let (btn_text, bg, fg) = if cfg.auto_sync_enabled {
                if cfg.dry_run {
                    ("● 자동 측정 실행 중 [Dry-Run] (중지)", CLR_AMBER, Color32::WHITE)
                } else {
                    ("● 자동 동기화 실행 중 (중지)", CLR_GREEN, Color32::WHITE)
                }
            } else {
                (
                    "○ 자동 동기화 꺼짐 (시작)",
                    Color32::from_rgb(226, 232, 240),
                    Color32::from_rgb(51, 65, 85),
                )
            };

            let toggle_btn = egui::Button::new(RichText::new(btn_text).strong().color(fg)).fill(bg);
            if ui.add_sized([w_auto, btn_h], toggle_btn).clicked() {
                self.toggle_auto_sync();
            }
        });

        ui.add_space(8.0);

        // 4. Full-Width History Card (fills remaining vertical space, wraps detail column cleanly)
        card_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(ui.available_height());
            ui.label(RichText::new("최근 측정 / 동기화 이력").strong());
            ui.add_space(4.0);

            let detail_max_w = (ui.available_width() - 410.0).max(160.0);

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    egui::Grid::new("history_table")
                        .striped(true)
                        .num_columns(6)
                        .spacing([8.0, 5.0])
                        .show(ui, |ui| {
                            ui.add_sized([58.0, 18.0], egui::Label::new(RichText::new("시각").strong().color(TEXT_MUTED)));
                            ui.add_sized([110.0, 18.0], egui::Label::new(RichText::new("상태").strong().color(TEXT_MUTED)));
                            ui.add_sized([68.0, 18.0], egui::Label::new(RichText::new("모드").strong().color(TEXT_MUTED)));
                            ui.add_sized([72.0, 18.0], egui::Label::new(RichText::new("오차(ms)").strong().color(TEXT_MUTED)));
                            ui.add_sized([60.0, 18.0], egui::Label::new(RichText::new("RTT(ms)").strong().color(TEXT_MUTED)));
                            ui.label(RichText::new("상세").strong().color(TEXT_MUTED));
                            ui.end_row();

                            if history.is_empty() {
                                ui.label(RichText::new("-").color(TEXT_MUTED));
                                ui.label(RichText::new("이력 없음").color(TEXT_MUTED));
                                ui.label("");
                                ui.label("");
                                ui.label("");
                                ui.add(
                                    egui::Label::new(
                                        RichText::new("'지금 측정'을 눌러 NTP 서버 응답을 확인하세요.").color(TEXT_MUTED),
                                    )
                                    .wrap(),
                                );
                                ui.end_row();
                            } else {
                                for item in &history {
                                    ui.monospace(item.timestamp_ref.format("%H:%M:%S").to_string());
                                    let st_color = match item.status {
                                        SyncStatus::Synced | SyncStatus::SkippedDeadband => CLR_GREEN,
                                        SyncStatus::DryRun | SyncStatus::SkippedBlackout => CLR_AMBER,
                                        _ => CLR_RED,
                                    };
                                    ui.label(RichText::new(item.status.as_str()).strong().color(st_color));
                                    ui.label(item.mode.short_ko());
                                    ui.monospace(
                                        item.effective_offset_ms
                                            .map(|v| format!("{v:+.2}"))
                                            .unwrap_or_else(|| "-".to_string()),
                                    );
                                    ui.monospace(
                                        item.rtt_ms
                                            .map(|v| format!("{v:.2}"))
                                            .unwrap_or_else(|| "-".to_string()),
                                    );
                                    ui.vertical(|ui| {
                                        ui.set_max_width(detail_max_w);
                                        ui.add(egui::Label::new(&item.message).wrap());
                                    });
                                    ui.end_row();
                                }
                            }
                        });
                });
        });
    }

    fn render_settings(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // 1. Time Source (NTP / NMEA Serial / TCP / UDP) & Interval
                full_width_card(ui, |ui| {
                    ui.label(RichText::new("1. 시간 소스 및 주기 설정").size(14.0).strong());
                    ui.add_space(4.0);

                    ui.horizontal_wrapped(|ui| {
                        for src in [
                            TimeSource::Ntp,
                            TimeSource::NmeaSerial,
                            TimeSource::NmeaTcp,
                            TimeSource::NmeaUdp,
                        ] {
                            ui.radio_value(&mut self.edit_cfg.time_source, src, src.label_ko());
                        }
                    });
                    ui.add_space(4.0);

                    egui::Grid::new("set_source")
                        .num_columns(2)
                        .min_col_width(185.0)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            match self.edit_cfg.time_source {
                                TimeSource::Ntp => {
                                    ui.label("NTP 서버 주소");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.edit_cfg.ntp_server)
                                            .desired_width(280.0)
                                            .hint_text("예: 192.168.0.10 또는 pool.ntp.org"),
                                    );
                                    ui.end_row();

                                    ui.label("포트 (UDP) / 버전");
                                    ui.horizontal(|ui| {
                                        ui.add(egui::TextEdit::singleline(&mut self.edit_port_str).desired_width(70.0));
                                        ui.add_space(12.0);
                                        ui.radio_value(&mut self.edit_cfg.ntp_version, 3, "NTP v3");
                                        ui.radio_value(&mut self.edit_cfg.ntp_version, 4, "NTP v4");
                                    });
                                    ui.end_row();

                                    ui.label("응답 타임아웃 / 샘플 수");
                                    ui.horizontal(|ui| {
                                        ui.add(egui::TextEdit::singleline(&mut self.edit_timeout_str).desired_width(70.0));
                                        ui.label("초");
                                        ui.add_space(16.0);
                                        ui.add(
                                            egui::DragValue::new(&mut self.edit_cfg.sample_count)
                                                .range(1..=7)
                                                .suffix(" 회 (최소 RTT 채택)"),
                                        );
                                    });
                                    ui.end_row();
                                }
                                TimeSource::NmeaSerial => {
                                    ui.label("COM 시리얼 포트");
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.edit_cfg.nmea_com_port)
                                                .desired_width(80.0)
                                                .hint_text("COM3"),
                                        );
                                        if ui.button("포트 스캔").clicked() {
                                            self.available_com_ports = list_available_com_ports();
                                        }
                                        if self.available_com_ports.is_empty() {
                                            ui.label(RichText::new("(감지된 COM 포트 없음)").color(TEXT_MUTED));
                                        } else {
                                            for p in &self.available_com_ports {
                                                if ui.small_button(p).clicked() {
                                                    self.edit_cfg.nmea_com_port = p.clone();
                                                }
                                            }
                                        }
                                    });
                                    ui.end_row();

                                    ui.label("보드레이트 (bps)");
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.edit_nmea_baud_str)
                                                .desired_width(80.0),
                                        );
                                        for b in [4800u32, 9600, 19200, 38400, 57600, 115200] {
                                            if ui.small_button(b.to_string()).clicked() {
                                                self.edit_nmea_baud_str = b.to_string();
                                            }
                                        }
                                    });
                                    ui.end_row();

                                    ui.label("수신 타임아웃 / Fix 검증");
                                    ui.horizontal(|ui| {
                                        ui.add(egui::TextEdit::singleline(&mut self.edit_timeout_str).desired_width(70.0));
                                        ui.label("초");
                                        ui.add_space(12.0);
                                        ui.checkbox(
                                            &mut self.edit_cfg.nmea_require_valid_fix,
                                            "GPS 유효 수신(Fix=A)만 허용",
                                        );
                                    });
                                    ui.end_row();
                                }
                                TimeSource::NmeaTcp => {
                                    ui.label("NMEA TCP 서버 주소");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.edit_cfg.nmea_tcp_host)
                                            .desired_width(240.0)
                                            .hint_text("예: 192.168.0.50"),
                                    );
                                    ui.end_row();

                                    ui.label("TCP 포트 / 타임아웃");
                                    ui.horizontal(|ui| {
                                        ui.add(egui::TextEdit::singleline(&mut self.edit_nmea_tcp_port_str).desired_width(80.0));
                                        ui.add_space(12.0);
                                        ui.label("타임아웃:");
                                        ui.add(egui::TextEdit::singleline(&mut self.edit_timeout_str).desired_width(60.0));
                                        ui.label("초");
                                    });
                                    ui.end_row();

                                    ui.label("GPS Fix 검증");
                                    ui.checkbox(
                                        &mut self.edit_cfg.nmea_require_valid_fix,
                                        "GPS 유효 수신(Fix=A)만 허용 ($ZDA / $RMC 지원)",
                                    );
                                    ui.end_row();
                                }
                                TimeSource::NmeaUdp => {
                                    ui.label("NMEA UDP 수신 포트");
                                    ui.horizontal(|ui| {
                                        ui.add(egui::TextEdit::singleline(&mut self.edit_nmea_udp_port_str).desired_width(80.0));
                                        ui.add_space(12.0);
                                        ui.label("타임아웃:");
                                        ui.add(egui::TextEdit::singleline(&mut self.edit_timeout_str).desired_width(60.0));
                                        ui.label("초");
                                    });
                                    ui.end_row();

                                    ui.label("GPS Fix 검증");
                                    ui.checkbox(
                                        &mut self.edit_cfg.nmea_require_valid_fix,
                                        "GPS 유효 수신(Fix=A)만 허용 ($ZDA / $RMC 지원)",
                                    );
                                    ui.end_row();
                                }
                            }

                            ui.label("동기화 주기");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut self.edit_interval_str).desired_width(90.0));
                                let sec_hint = self
                                    .edit_interval_str
                                    .trim()
                                    .parse::<f64>()
                                    .map(|s| format!("초 (= {}, 범위 1~86400)", format_ms_human(s * 1000.0, false)))
                                    .unwrap_or_else(|_| "초 (1 ~ 86400)".to_string());
                                ui.label(RichText::new(sec_hint).color(TEXT_MUTED));
                            });
                            ui.end_row();
                        });

                    if self.edit_cfg.time_source != TimeSource::Ntp {
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new("※ NMEA-0183 ($GPZDA/$GNZDA, $GPRMC/$GNRMC, 시간만 싱크 시 $GPGGA) 자동 파싱 및 XOR 체크섬 검증 지원. 직렬 지연 보정은 아래 '추가 수동 오프셋(ms)'을 활용하세요.")
                                .size(11.5)
                                .color(TEXT_MUTED),
                        );
                    }
                });

                ui.add_space(8.0);

                // 2. Sync Mode & GPS Rollover
                full_width_card(ui, |ui| {
                    ui.label(RichText::new("2. 동기화 모드 및 GPS 롤오버 오프셋 보정").size(14.0).strong());
                    ui.add_space(4.0);
                    ui.radio_value(
                        &mut self.edit_cfg.sync_mode,
                        SyncMode::Normal,
                        "표준 모드 (기본 — 보정 없이 서버 날짜+시간 그대로 동기화)",
                    );
                    ui.radio_value(
                        &mut self.edit_cfg.sync_mode,
                        SyncMode::TimeOnly,
                        "시간만 싱크 (서버 년월일 무시, 시:분:초만 동기화)",
                    );
                    ui.radio_value(
                        &mut self.edit_cfg.sync_mode,
                        SyncMode::RolloverFull,
                        "GPS 롤오버 오프셋 보정 사용 (보정된 년월일 + 시간 모두 동기화)",
                    );

                    ui.add_space(4.0);
                    egui::Grid::new("set_roll")
                        .num_columns(2)
                        .min_col_width(185.0)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            let roll_on = self.edit_cfg.sync_mode == SyncMode::RolloverFull;
                            ui.label("GPS 주차 보정");
                            ui.add_enabled_ui(roll_on, |ui| {
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.edit_rollover_weeks_str)
                                            .desired_width(80.0),
                                    );
                                    let w = self.edit_rollover_weeks_str.trim().parse::<i32>().unwrap_or(1024);
                                    let days = w * 7;
                                    let years = f64::from(days) / 365.2425;
                                    ui.label(
                                        RichText::new(format!("주 (= {days:+}일, 약 {years:+.2}년)"))
                                            .color(TEXT_MUTED),
                                    );
                                });
                            });
                            ui.end_row();

                            ui.label("추가 수동 오프셋");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.edit_manual_offset_str)
                                        .desired_width(90.0),
                                );
                                let hint = self
                                    .edit_manual_offset_str
                                    .trim()
                                    .parse::<f64>()
                                    .map(|v| format!("ms (= {}, 윤초 등 고정 오차 보정용)", format_ms_human(v, true)))
                                    .unwrap_or_else(|_| "ms (윤초 등 고정 오차 보정용)".to_string());
                                ui.label(RichText::new(hint).color(TEXT_MUTED));
                            });
                            ui.end_row();
                        });
                });

                ui.add_space(8.0);

                // 3. Reference Timezone & Blackout Windows
                full_width_card(ui, |ui| {
                    ui.label(
                        RichText::new("3. 기준 시간대 및 동기화 제외 시간대 설정")
                            .size(14.0)
                            .strong(),
                    );
                    ui.add_space(4.0);

                    let local_off = *Local::now().offset();
                    let loc_min = local_off.local_minus_utc() / 60;
                    let loc_sign = if loc_min >= 0 { "+" } else { "-" };
                    let loc_label = format!(
                        "시스템 로컬 시간대 사용 (기본, 현재 UTC{}{:02}:{:02})",
                        loc_sign,
                        loc_min.abs() / 60,
                        loc_min.abs() % 60
                    );

                    ui.horizontal(|ui| {
                        ui.radio_value(
                            &mut self.edit_cfg.timezone_mode,
                            TimezoneMode::Local,
                            loc_label,
                        );
                    });

                    ui.horizontal(|ui| {
                        ui.radio_value(
                            &mut self.edit_cfg.timezone_mode,
                            TimezoneMode::FixedOffset,
                            "수동 시간대 지정 (고정 UTC 오프셋):",
                        );
                        ui.add_enabled_ui(self.edit_cfg.timezone_mode == TimezoneMode::FixedOffset, |ui| {
                            ui.label("UTC");
                            ui.add(
                                egui::DragValue::new(&mut self.edit_tz_hour)
                                    .range(-12..=14)
                                    .suffix(" 시"),
                            );
                            ui.add(
                                egui::DragValue::new(&mut self.edit_tz_min)
                                    .range(0..=45)
                                    .speed(15)
                                    .suffix(" 분"),
                            );
                            let sign = if self.edit_tz_hour < 0 { "-" } else { "+" };
                            let total_min = (self.edit_tz_hour * 60)
                                + (if self.edit_tz_hour < 0 { -1 } else { 1 } * self.edit_tz_min.abs());
                            let preview_now = chrono::FixedOffset::east_opt(total_min.clamp(-720, 840) * 60)
                                .map(|off| Utc::now().with_timezone(&off).format("%H:%M:%S").to_string())
                                .unwrap_or_else(|| "-".to_string());
                            ui.label(
                                RichText::new(format!(
                                    "(= UTC{}{:02}:{:02}, 현재 {})",
                                    sign,
                                    self.edit_tz_hour.abs(),
                                    self.edit_tz_min.abs(),
                                    preview_now
                                ))
                                .color(TEXT_MUTED),
                            );
                        });
                    });

                    ui.label(
                        RichText::new("※ 자정 회피·정시 전후 제외 판정은 위 기준 시간대를 사용하며, 실제 시간 오차 계산과 Windows 시계 적용은 항상 UTC 기준으로 처리되어 서머타임 영향을 받지 않습니다.")
                            .size(11.5)
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.edit_cfg.blackout_enabled, "자정 회피 시간대 사용");
                        ui.add_space(16.0);
                        ui.add_enabled_ui(self.edit_cfg.blackout_enabled, |ui| {
                            ui.label("시작:");
                            ui.add(
                                egui::DragValue::new(&mut self.edit_cfg.blackout_start_hour)
                                    .range(0..=23)
                                    .suffix(" 시"),
                            );
                            ui.label("~ 종료:");
                            ui.add(
                                egui::DragValue::new(&mut self.edit_cfg.blackout_end_hour)
                                    .range(0..=23)
                                    .suffix(" 시"),
                            );
                        });
                    });

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.edit_cfg.hourly_blackout_enabled, "정시 전후 제외 사용");
                        ui.add_space(28.0);
                        ui.add_enabled_ui(self.edit_cfg.hourly_blackout_enabled, |ui| {
                            ui.label("정시 전:");
                            ui.add(
                                egui::DragValue::new(&mut self.edit_cfg.hourly_blackout_before_min)
                                    .range(0..=29)
                                    .suffix(" 분"),
                            );
                            ui.label("~ 정시 후:");
                            ui.add(
                                egui::DragValue::new(&mut self.edit_cfg.hourly_blackout_after_min)
                                    .range(0..=29)
                                    .suffix(" 분"),
                            );

                            let b = self.edit_cfg.hourly_blackout_before_min;
                            let a = self.edit_cfg.hourly_blackout_after_min;
                            let preview = match (b > 0, a > 0) {
                                (true, true) => format!("(매시 :{:02} ~ :{:02} 제외)", 60 - b, a - 1),
                                (true, false) => format!("(매시 :{:02} ~ :59 제외)", 60 - b),
                                (false, true) => format!("(매시 :00 ~ :{:02} 제외)", a - 1),
                                (false, false) => "(제외 없음)".to_string(),
                            };
                            ui.label(RichText::new(preview).color(TEXT_MUTED));
                        });
                    });
                });

                ui.add_space(8.0);

                // 4. Safety Guards
                full_width_card(ui, |ui| {
                    ui.label(RichText::new("4. 안전장치 (비정상 GPS 시간 차단)").size(14.0).strong());
                    ui.add_space(4.0);
                    egui::Grid::new("set_safe")
                        .num_columns(2)
                        .min_col_width(185.0)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("최대 허용 오차");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut self.edit_max_offset_str).desired_width(100.0));
                                let hint = self
                                    .edit_max_offset_str
                                    .trim()
                                    .parse::<f64>()
                                    .map(|v| format!("ms (= {}) 초과 시 동기화 차단", format_ms_human(v, false)))
                                    .unwrap_or_else(|_| "ms 초과 시 동기화 차단".to_string());
                                ui.label(RichText::new(hint).color(TEXT_MUTED));
                            });
                            ui.end_row();

                            ui.label("최소 변경 기준 (Deadband)");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut self.edit_min_offset_str).desired_width(100.0));
                                let hint = self
                                    .edit_min_offset_str
                                    .trim()
                                    .parse::<f64>()
                                    .map(|v| format!("ms (= {}) 미만은 변경 생략", format_ms_human(v, false)))
                                    .unwrap_or_else(|_| "ms 미만은 변경 생략".to_string());
                                ui.label(RichText::new(hint).color(TEXT_MUTED));
                            });
                            ui.end_row();

                            ui.label("최대 허용 RTT");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut self.edit_max_rtt_str).desired_width(100.0));
                                let hint = self
                                    .edit_max_rtt_str
                                    .trim()
                                    .parse::<f64>()
                                    .map(|v| format!("ms (= {}) 초과 시 샘플 폐기", format_ms_human(v, false)))
                                    .unwrap_or_else(|_| "ms 초과 시 샘플 폐기".to_string());
                                ui.label(RichText::new(hint).color(TEXT_MUTED));
                            });
                            ui.end_row();
                        });

                    ui.add_space(4.0);
                    ui.checkbox(
                        &mut self.edit_cfg.ignore_unsync_flags,
                        "롤오버 서버의 비정상 플래그(LI=3, Stratum=0/16) 허용",
                    );
                    ui.checkbox(
                        &mut self.edit_cfg.dry_run,
                        "Dry-Run 모드 (오차 측정만 하고 Windows 시간은 변경하지 않음)",
                    );
                });

                ui.add_space(8.0);

                // 5. System, Logging & Autostart
                full_width_card(ui, |ui| {
                    ui.label(RichText::new("5. 트레이, 로그 크기 제한 및 Windows 시작 설정").size(14.0).strong());
                    ui.add_space(4.0);
                    ui.checkbox(&mut self.edit_cfg.start_minimized, "프로그램 시작 시 트레이로 최소화");

                    ui.horizontal(|ui| {
                        ui.label("로그 파일 최대 크기:");
                        ui.add(
                            egui::DragValue::new(&mut self.edit_cfg.log_max_mb)
                                .range(1..=100)
                                .suffix(" MB"),
                        );
                        ui.add_space(12.0);
                        ui.label("로테이션 백업:");
                        ui.add(
                            egui::DragValue::new(&mut self.edit_cfg.log_backup_count)
                                .range(0..=20)
                                .suffix(" 개 보관"),
                        );
                    });

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(if self.autostart_registered {
                            RichText::new("작업 스케줄러 자동 실행: 등록됨").strong().color(CLR_GREEN)
                        } else {
                            RichText::new("작업 스케줄러 자동 실행: 미등록").color(TEXT_MUTED)
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("자동 실행 해제").clicked() {
                                match unregister_autostart() {
                                    Ok(m) => self.notice_msg = Some((m, false, Instant::now())),
                                    Err(e) => self.notice_msg = Some((e, true, Instant::now())),
                                }
                                self.autostart_registered = is_autostart_registered();
                            }
                            if ui.button("부팅 시 자동 실행 등록").clicked() {
                                match register_autostart() {
                                    Ok(m) => self.notice_msg = Some((m, false, Instant::now())),
                                    Err(e) => self.notice_msg = Some((e, true, Instant::now())),
                                }
                                self.autostart_registered = is_autostart_registered();
                            }
                        });
                    });
                });
            });
    }

    fn render_logs(&mut self, ui: &mut egui::Ui) {
        if self.last_log_refresh.elapsed() >= Duration::from_secs(3) {
            let cur_size = std::fs::metadata(get_log_path()).map(|m| m.len()).unwrap_or(0);
            if cur_size != self.log_size_bytes {
                let (sz, txt) = self.logger.read_tail_lines(300);
                self.log_size_bytes = sz;
                self.log_text = txt;
            }
            self.last_log_refresh = Instant::now();
        }

        let (max_mb, backups) = self
            .shared
            .lock()
            .map(|st| (st.config.log_max_mb, st.config.log_backup_count))
            .unwrap_or((2, 3));

        card_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height(ui.available_height());

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{}  ({:.1} KB / 제한 {} MB × {}개)",
                        get_log_path().display(),
                        (self.log_size_bytes as f64) / 1024.0,
                        max_mb,
                        backups
                    ))
                    .size(12.5)
                    .color(TEXT_MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("폴더 열기").clicked() {
                        open_folder_in_explorer(&get_app_data_dir());
                    }
                    if ui.button("전체 복사").clicked() {
                        ui.ctx().copy_text(self.log_text.clone());
                    }
                    if ui.button("새로고침").clicked() {
                        let (sz, txt) = self.logger.read_tail_lines(300);
                        self.log_size_bytes = sz;
                        self.log_text = txt;
                        self.last_log_refresh = Instant::now();
                    }
                });
            });

            ui.add_space(6.0);
            ui.separator();

            let log_area_h = (ui.available_height() - 4.0).max(200.0);
            let log_area_w = ui.available_width();
            let mut readonly_text = self.log_text.as_str();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut readonly_text)
                            .font(egui::TextStyle::Monospace)
                            .min_size(Vec2::new(log_area_w, log_area_h))
                            .desired_width(f32::INFINITY),
                    );
                });
        });
    }
}
