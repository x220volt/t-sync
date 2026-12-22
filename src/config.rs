use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "T-Sync";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeSource {
    Ntp,
    NmeaSerial,
    NmeaTcp,
    NmeaUdp,
}

impl TimeSource {
    pub fn label_ko(self) -> &'static str {
        match self {
            TimeSource::Ntp => "NTP 서버 (UDP)",
            TimeSource::NmeaSerial => "NMEA 시리얼 (COM)",
            TimeSource::NmeaTcp => "NMEA TCP 스트림",
            TimeSource::NmeaUdp => "NMEA UDP 수신",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    Normal,
    TimeOnly,
    RolloverFull,
}

impl SyncMode {
    pub fn label_ko(self) -> &'static str {
        match self {
            SyncMode::Normal => "표준 모드(날짜+시간)",
            SyncMode::TimeOnly => "시간만 싱크",
            SyncMode::RolloverFull => "롤오버 보정(날짜+시간)",
        }
    }

    pub fn short_ko(self) -> &'static str {
        match self {
            SyncMode::Normal => "표준(전체)",
            SyncMode::TimeOnly => "시간만",
            SyncMode::RolloverFull => "롤오버(전체)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimezoneMode {
    Local,
    FixedOffset,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    // Time Source
    pub time_source: TimeSource,

    // NTP Server
    pub ntp_server: String,
    pub ntp_port: u16,
    pub ntp_version: u8,
    pub timeout_sec: f64,
    pub sample_count: usize,

    // NMEA GPS Source
    pub nmea_com_port: String,
    pub nmea_baud_rate: u32,
    pub nmea_tcp_host: String,
    pub nmea_tcp_port: u16,
    pub nmea_udp_port: u16,
    pub nmea_require_valid_fix: bool,

    // Sync Schedule
    pub sync_interval_sec: u32,
    pub auto_sync_enabled: bool,

    // Sync Mode & GPS Rollover
    pub sync_mode: SyncMode,
    pub rollover_weeks: i32,
    pub manual_offset_ms: f64,

    // Reference Timezone & Blackout Windows
    pub timezone_mode: TimezoneMode,
    pub timezone_offset_min: i32, // e.g. +540 = UTC+09:00, -300 = UTC-05:00
    pub blackout_enabled: bool,
    pub blackout_start_hour: u32,
    pub blackout_end_hour: u32,
    pub hourly_blackout_enabled: bool,
    pub hourly_blackout_before_min: u32,
    pub hourly_blackout_after_min: u32,

    // Safety Guards
    pub max_offset_ms: f64,
    pub min_offset_ms: f64,
    pub max_rtt_ms: f64,
    pub ignore_unsync_flags: bool,
    pub dry_run: bool,

    // UI & Logging
    pub start_minimized: bool,
    pub show_notifications: bool,
    pub log_max_mb: u32,
    pub log_backup_count: u32,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            time_source: TimeSource::Ntp,
            ntp_server: "pool.ntp.org".to_string(),
            ntp_port: 123,
            ntp_version: 3,
            timeout_sec: 3.0,
            sample_count: 3,
            nmea_com_port: "COM3".to_string(),
            nmea_baud_rate: 9600,
            nmea_tcp_host: "192.168.0.50".to_string(),
            nmea_tcp_port: 10110,
            nmea_udp_port: 10110,
            nmea_require_valid_fix: true,
            sync_interval_sec: 300,
            auto_sync_enabled: false, // Off by default for safety
            sync_mode: SyncMode::Normal,
            rollover_weeks: 1024,
            manual_offset_ms: 0.0,
            timezone_mode: TimezoneMode::Local,
            timezone_offset_min: 540, // Default manual preset: UTC+09:00 (KST)
            blackout_enabled: true,
            blackout_start_hour: 23,
            blackout_end_hour: 1,
            hourly_blackout_enabled: false,
            hourly_blackout_before_min: 10,
            hourly_blackout_after_min: 10,
            max_offset_ms: 600_000.0,
            min_offset_ms: 20.0,
            max_rtt_ms: 1000.0,
            ignore_unsync_flags: true,
            dry_run: false,
            // UI & Logging
            start_minimized: false,
            show_notifications: true,
            log_max_mb: 2,
            log_backup_count: 3,
        }
    }
}

pub fn get_app_data_dir() -> PathBuf {
    let base = std::env::var("APPDATA")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    let dir = PathBuf::from(base).join(APP_NAME);
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn get_config_path() -> PathBuf {
    get_app_data_dir().join("config.json")
}

pub fn get_log_path() -> PathBuf {
    get_app_data_dir().join("t_sync.log")
}

impl SyncConfig {
    pub fn validate(&mut self) {
        self.ntp_server = self.ntp_server.trim().to_string();
        if self.ntp_server.is_empty() {
            self.ntp_server = "pool.ntp.org".to_string();
        }
        if self.ntp_port == 0 {
            self.ntp_port = 123;
        }
        self.ntp_version = if self.ntp_version >= 4 { 4 } else { 3 };
        self.timeout_sec = self.timeout_sec.clamp(0.5, 30.0);
        self.sample_count = self.sample_count.clamp(1, 7);
        self.nmea_com_port = self.nmea_com_port.trim().to_uppercase();
        if self.nmea_com_port.is_empty() {
            self.nmea_com_port = "COM3".to_string();
        }
        self.nmea_baud_rate = self.nmea_baud_rate.clamp(1200, 921_600);
        self.nmea_tcp_host = self.nmea_tcp_host.trim().to_string();
        if self.nmea_tcp_host.is_empty() {
            self.nmea_tcp_host = "192.168.0.50".to_string();
        }
        if self.nmea_tcp_port == 0 {
            self.nmea_tcp_port = 10110;
        }
        if self.nmea_udp_port == 0 {
            self.nmea_udp_port = 10110;
        }
        self.sync_interval_sec = self.sync_interval_sec.clamp(1, 86400);
        self.rollover_weeks = self.rollover_weeks.clamp(-4096, 4096);
        self.manual_offset_ms = self.manual_offset_ms.clamp(-3_600_000.0, 3_600_000.0);
        self.timezone_offset_min = self.timezone_offset_min.clamp(-720, 840); // UTC-12:00 .. UTC+14:00
        self.blackout_start_hour %= 24;
        self.blackout_end_hour %= 24;
        self.hourly_blackout_before_min = self.hourly_blackout_before_min.min(29);
        self.hourly_blackout_after_min = self.hourly_blackout_after_min.min(29);
        self.max_offset_ms = self.max_offset_ms.clamp(100.0, 86_400_000.0);
        self.min_offset_ms = self.min_offset_ms.clamp(0.0, 60_000.0);
        self.max_rtt_ms = self.max_rtt_ms.clamp(10.0, 30_000.0);
        self.log_max_mb = self.log_max_mb.clamp(1, 100);
        self.log_backup_count = self.log_backup_count.clamp(0, 20);
    }

    pub fn source_summary(&self) -> String {
        match self.time_source {
            TimeSource::Ntp => format!("{}:{} (NTP v{})", self.ntp_server, self.ntp_port, self.ntp_version),
            TimeSource::NmeaSerial => format!("{} @ {} bps (NMEA 시리얼)", self.nmea_com_port, self.nmea_baud_rate),
            TimeSource::NmeaTcp => format!("{}:{} (NMEA TCP)", self.nmea_tcp_host, self.nmea_tcp_port),
            TimeSource::NmeaUdp => format!("0.0.0.0:{} (NMEA UDP)", self.nmea_udp_port),
        }
    }

    pub fn resolved_fixed_offset(&self) -> chrono::FixedOffset {
        match self.timezone_mode {
            TimezoneMode::Local => *chrono::Local::now().offset(),
            TimezoneMode::FixedOffset => {
                let secs = self.timezone_offset_min.clamp(-720, 840) * 60;
                chrono::FixedOffset::east_opt(secs)
                    .unwrap_or_else(|| *chrono::Local::now().offset())
            }
        }
    }

    pub fn timezone_label(&self) -> String {
        let offset = self.resolved_fixed_offset();
        let total_min = offset.local_minus_utc() / 60;
        let sign = if total_min >= 0 { "+" } else { "-" };
        let abs_min = total_min.abs();
        let h = abs_min / 60;
        let m = abs_min % 60;
        match self.timezone_mode {
            TimezoneMode::Local => format!("로컬 (UTC{sign}{h:02}:{m:02})"),
            TimezoneMode::FixedOffset => format!("수동 (UTC{sign}{h:02}:{m:02})"),
        }
    }

    pub fn load() -> Self {
        Self::load_from(&get_config_path())
    }

    pub fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<Self>(&text) {
                Ok(mut cfg) => {
                    cfg.validate();
                    cfg
                }
                Err(_) => Self::default(),
            },
            Err(_) => Self::default(),
        }
    }

    pub fn save(&mut self) -> Result<(), String> {
        self.validate();
        let path = get_config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("설정 폴더 생성 실패: {e}"))?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| format!("JSON 직렬화 실패: {e}"))?;
        fs::write(&path, json).map_err(|e| format!("설정 저장 실패: {e}"))
    }
}
