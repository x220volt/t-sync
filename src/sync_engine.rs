use crate::config::{SyncConfig, SyncMode, TimeSource};
use crate::logger::AppLogger;
use crate::nmea_client::query_nmea;
use crate::ntp_client::{query_ntp_best, NtpSample};
use crate::win_time::set_windows_utc_time;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, FixedOffset, Timelike, Utc};

pub const SECONDS_PER_DAY: f64 = 86_400.0;
pub const HALF_DAY_SECONDS: f64 = 43_200.0;
pub const SECONDS_PER_WEEK: i64 = 7 * 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStatus {
    Synced,
    DryRun,
    SkippedBlackout,
    SkippedDeadband,
    BlockedThreshold,
    BlockedRtt,
    BlockedFlags,
    BlockedYear,
    Error,
}

impl SyncStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncStatus::Synced => "SYNCED",
            SyncStatus::DryRun => "DRY_RUN",
            SyncStatus::SkippedBlackout => "SKIPPED_BLACKOUT",
            SyncStatus::SkippedDeadband => "SKIPPED_DEADBAND",
            SyncStatus::BlockedThreshold => "BLOCKED_THRESHOLD",
            SyncStatus::BlockedRtt => "BLOCKED_RTT",
            SyncStatus::BlockedFlags => "BLOCKED_FLAGS",
            SyncStatus::BlockedYear => "BLOCKED_YEAR",
            SyncStatus::Error => "ERROR",
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SyncResult {
    pub timestamp_ref: DateTime<FixedOffset>,
    pub status: SyncStatus,
    pub message: String,
    pub mode: SyncMode,
    pub raw_server_utc: Option<DateTime<Utc>>,
    pub corrected_server_utc: Option<DateTime<Utc>>,
    pub effective_offset_ms: Option<f64>,
    pub raw_offset_ms: Option<f64>,
    pub rtt_ms: Option<f64>,
    pub stratum: Option<u8>,
    pub leap_indicator: Option<u8>,
    pub source_detail: Option<String>,
    pub applied: bool,
}

pub fn is_in_blackout_window(hour: u32, start_hour: u32, end_hour: u32) -> bool {
    let h = hour % 24;
    let s = start_hour % 24;
    let e = end_hour % 24;
    if s == e {
        return false;
    }
    if s < e {
        h >= s && h < e
    } else {
        h >= s || h < e
    }
}

pub fn is_in_hourly_blackout(minute: u32, before_min: u32, after_min: u32) -> bool {
    let m = minute % 60;
    let in_after = after_min > 0 && m < after_min.min(29);
    let in_before = before_min > 0 && m >= 60u32.saturating_sub(before_min.min(29));
    in_before || in_after
}

pub fn normalize_time_of_day_offset_sec(offset_sec: f64) -> f64 {
    ((offset_sec + HALF_DAY_SECONDS).rem_euclid(SECONDS_PER_DAY)) - HALF_DAY_SECONDS
}

pub fn compute_sync_plan(sample: &NtpSample, config: &SyncConfig) -> (DateTime<Utc>, DateTime<Utc>, f64) {
    let local_utc = sample.local_utc_at_t4();
    let raw_server_utc = sample.server_utc_at_t4();
    let manual_ms = config.manual_offset_ms;

    match config.sync_mode {
        SyncMode::Normal => {
            let add_us = (manual_ms * 1000.0).round() as i64;
            let corrected_utc = raw_server_utc + ChronoDuration::microseconds(add_us);
            let diff_ns = (corrected_utc - local_utc).num_nanoseconds().unwrap_or(0);
            let eff_offset_ms = (diff_ns as f64) / 1_000_000.0;
            (corrected_utc, corrected_utc, eff_offset_ms)
        }
        SyncMode::RolloverFull => {
            let rollover_ms = i64::from(config.rollover_weeks) * SECONDS_PER_WEEK * 1000;
            let total_add_ms = rollover_ms + (manual_ms.round() as i64);
            let corrected_utc = raw_server_utc + ChronoDuration::milliseconds(total_add_ms);
            let diff_ns = (corrected_utc - local_utc).num_nanoseconds().unwrap_or(0);
            let eff_offset_ms = (diff_ns as f64) / 1_000_000.0;
            (corrected_utc, corrected_utc, eff_offset_ms)
        }
        SyncMode::TimeOnly => {
            let raw_offset_sec = (sample.raw_offset_ms + manual_ms) / 1000.0;
            let eff_offset_sec = normalize_time_of_day_offset_sec(raw_offset_sec);
            let eff_offset_ms = eff_offset_sec * 1000.0;
            let target_utc = local_utc + ChronoDuration::microseconds((eff_offset_ms * 1000.0).round() as i64);
            (target_utc, target_utc, eff_offset_ms)
        }
    }
}

pub fn run_sync_once(
    config: &SyncConfig,
    force_dry_run: bool,
    ignore_blackout: bool,
    logger: Option<&AppLogger>,
) -> SyncResult {
    let ref_now = Utc::now().with_timezone(&config.resolved_fixed_offset());
    run_sync_with_hooks(
        config,
        force_dry_run,
        ignore_blackout,
        ref_now,
        |cfg| match cfg.time_source {
            TimeSource::Ntp => query_ntp_best(
                &cfg.ntp_server,
                cfg.ntp_port,
                cfg.ntp_version,
                cfg.timeout_sec,
                cfg.sample_count,
            ),
            TimeSource::NmeaSerial | TimeSource::NmeaTcp | TimeSource::NmeaUdp => query_nmea(cfg),
        },
        set_windows_utc_time,
        logger,
    )
}

pub fn run_sync_with_hooks<Q, S>(
    config: &SyncConfig,
    force_dry_run: bool,
    ignore_blackout: bool,
    now_ref: DateTime<FixedOffset>,
    query_fn: Q,
    set_time_fn: S,
    logger: Option<&AppLogger>,
) -> SyncResult
where
    Q: FnOnce(&SyncConfig) -> Result<NtpSample, String>,
    S: FnOnce(DateTime<Utc>) -> Result<(), String>,
{
    let dry_run = force_dry_run || config.dry_run;

    // 1. Blackout checks (daily midnight window & top-of-hour window, evaluated in configured reference timezone)
    if !ignore_blackout && !force_dry_run {
        if config.blackout_enabled
            && is_in_blackout_window(now_ref.hour(), config.blackout_start_hour, config.blackout_end_hour)
        {
            let msg = format!(
                "제외 시간대({:02}:00~{:02}:00, {})이므로 동기화를 건너뜁니다.",
                config.blackout_start_hour,
                config.blackout_end_hour,
                config.timezone_label()
            );
            if let Some(log) = logger {
                log.info(&format!("[SKIPPED_BLACKOUT] {msg}"));
            }
            return SyncResult {
                timestamp_ref: now_ref,
                status: SyncStatus::SkippedBlackout,
                message: msg,
                mode: config.sync_mode,
                raw_server_utc: None,
                corrected_server_utc: None,
                effective_offset_ms: None,
                raw_offset_ms: None,
                rtt_ms: None,
                stratum: None,
                leap_indicator: None,
                source_detail: None,
                applied: false,
            };
        }

        if config.hourly_blackout_enabled
            && is_in_hourly_blackout(
                now_ref.minute(),
                config.hourly_blackout_before_min,
                config.hourly_blackout_after_min,
            )
        {
            let msg = format!(
                "정시 전후 제외 구간(정시 전 {}분 ~ 정시 후 {}분, 현재 {:02}분, {})이므로 동기화를 건너뜁니다.",
                config.hourly_blackout_before_min,
                config.hourly_blackout_after_min,
                now_ref.minute(),
                config.timezone_label()
            );
            if let Some(log) = logger {
                log.info(&format!("[SKIPPED_BLACKOUT] {msg}"));
            }
            return SyncResult {
                timestamp_ref: now_ref,
                status: SyncStatus::SkippedBlackout,
                message: msg,
                mode: config.sync_mode,
                raw_server_utc: None,
                corrected_server_utc: None,
                effective_offset_ms: None,
                raw_offset_ms: None,
                rtt_ms: None,
                stratum: None,
                leap_indicator: None,
                source_detail: None,
                applied: false,
            };
        }
    }

    // 2. Query NTP / NMEA source
    let sample = match query_fn(config) {
        Ok(s) => s,
        Err(err) => {
            if let Some(log) = logger {
                log.error(&format!("[ERROR] {err}"));
            }
            return SyncResult {
                timestamp_ref: now_ref,
                status: SyncStatus::Error,
                message: err,
                mode: config.sync_mode,
                raw_server_utc: None,
                corrected_server_utc: None,
                effective_offset_ms: None,
                raw_offset_ms: None,
                rtt_ms: None,
                stratum: None,
                leap_indicator: None,
                source_detail: None,
                applied: false,
            };
        }
    };

    let raw_server_utc = sample.server_utc_at_t4();
    let (corrected_utc, target_utc, eff_offset_ms) = compute_sync_plan(&sample, config);

    let make_res = |status: SyncStatus, message: String, applied: bool| SyncResult {
        timestamp_ref: now_ref,
        status,
        message,
        mode: config.sync_mode,
        raw_server_utc: Some(raw_server_utc),
        corrected_server_utc: Some(corrected_utc),
        effective_offset_ms: Some(eff_offset_ms),
        raw_offset_ms: Some(sample.raw_offset_ms),
        rtt_ms: Some(sample.rtt_ms),
        stratum: Some(sample.stratum),
        leap_indicator: Some(sample.leap_indicator),
        source_detail: Some(sample.server.clone()),
        applied,
    };

    // 3. NTP flags guard (applies to NTP source)
    if config.time_source == TimeSource::Ntp
        && !config.ignore_unsync_flags
        && (sample.leap_indicator == 3 || sample.stratum == 0 || sample.stratum == 16)
    {
        let msg = format!(
            "NTP 서버 비정상 플래그 감지 (Stratum={}, LI={}) - 동기화 차단",
            sample.stratum, sample.leap_indicator
        );
        if let Some(log) = logger {
            log.warn(&format!("[BLOCKED_FLAGS] {msg}"));
        }
        return make_res(SyncStatus::BlockedFlags, msg, false);
    }

    // 4. RTT guard (applies to NTP source)
    if config.time_source == TimeSource::Ntp && sample.rtt_ms > config.max_rtt_ms {
        let msg = format!(
            "네트워크 지연(RTT) 초과: {:.1} ms > {:.1} ms - 동기화 차단",
            sample.rtt_ms, config.max_rtt_ms
        );
        if let Some(log) = logger {
            log.warn(&format!("[BLOCKED_RTT] {msg}"));
        }
        return make_res(SyncStatus::BlockedRtt, msg, false);
    }

    // 5. Year sanity guard (normal & rollover modes)
    if matches!(config.sync_mode, SyncMode::Normal | SyncMode::RolloverFull)
        && !(2020..=2099).contains(&target_utc.year())
    {
        let msg = format!(
            "적용 대상 연도({}년)가 정상 범위(2020~2099)를 벗어났습니다. 동기화 모드 또는 롤오버 주차 설정을 확인하세요.",
            target_utc.year()
        );
        if let Some(log) = logger {
            log.warn(&format!("[BLOCKED_YEAR] {msg}"));
        }
        return make_res(SyncStatus::BlockedYear, msg, false);
    }

    // 6. Max offset threshold guard
    if eff_offset_ms.abs() > config.max_offset_ms {
        let msg = format!(
            "안전장치 차단: 시간 오차({:+.1} ms)가 최대 허용치(±{:.0} ms)를 초과했습니다.",
            eff_offset_ms, config.max_offset_ms
        );
        if let Some(log) = logger {
            log.warn(&format!("[BLOCKED_THRESHOLD] {msg}"));
        }
        return make_res(SyncStatus::BlockedThreshold, msg, false);
    }

    // 7. Dry-run
    if dry_run {
        let msg = format!(
            "측정 완료 (Dry-Run): 오차 {:+.2} ms, RTT {:.2} ms",
            eff_offset_ms, sample.rtt_ms
        );
        if let Some(log) = logger {
            log.info(&format!(
                "[DRY_RUN] mode={:?} offset={:+.2}ms rtt={:.2}ms",
                config.sync_mode, eff_offset_ms, sample.rtt_ms
            ));
        }
        return make_res(SyncStatus::DryRun, msg, false);
    }

    // 8. Deadband
    if eff_offset_ms.abs() < config.min_offset_ms {
        let msg = format!(
            "오차({:+.2} ms)가 최소 기준(±{:.0} ms) 이내 - 변경 생략",
            eff_offset_ms, config.min_offset_ms
        );
        if let Some(log) = logger {
            log.info(&format!(
                "[SKIPPED_DEADBAND] mode={:?} offset={:+.2}ms rtt={:.2}ms",
                config.sync_mode, eff_offset_ms, sample.rtt_ms
            ));
        }
        return make_res(SyncStatus::SkippedDeadband, msg, false);
    }

    // 9. Apply Windows time
    let apply_target_utc = Utc::now() + ChronoDuration::microseconds((eff_offset_ms * 1000.0).round() as i64);
    if let Err(err) = set_time_fn(apply_target_utc) {
        if let Some(log) = logger {
            log.error(&format!("[ERROR] {err}"));
        }
        return make_res(SyncStatus::Error, err, false);
    }

    let msg = format!(
        "동기화 완료 [{}]: 오차 {:+.2} ms 보정 (RTT {:.2} ms)",
        config.sync_mode.label_ko(),
        eff_offset_ms,
        sample.rtt_ms
    );
    if let Some(log) = logger {
        log.info(&format!(
            "[SYNCED] mode={:?} offset={:+.2}ms rtt={:.2}ms raw_server={} applied_utc={}",
            config.sync_mode,
            eff_offset_ms,
            sample.rtt_ms,
            raw_server_utc.format("%Y-%m-%d %H:%M:%S%.3f"),
            apply_target_utc.format("%Y-%m-%d %H:%M:%S%.3f"),
        ));
    }
    make_res(SyncStatus::Synced, msg, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn make_sample(local_utc: DateTime<Utc>, server_utc: DateTime<Utc>, rtt_ms: f64) -> NtpSample {
        let t4 = local_utc.timestamp() as f64 + (local_utc.timestamp_subsec_nanos() as f64 / 1e9);
        let raw_offset_ms = (server_utc - local_utc).num_microseconds().unwrap() as f64 / 1000.0;
        NtpSample {
            server: "192.168.0.10".to_string(),
            port: 123,
            stratum: 1,
            leap_indicator: 0,
            version: 3,
            mode: 4,
            t4_unix: t4,
            rtt_ms,
            raw_offset_ms,
        }
    }

    #[test]
    fn test_blackout_spans_midnight() {
        assert!(is_in_blackout_window(23, 23, 1));
        assert!(is_in_blackout_window(0, 23, 1));
        assert!(!is_in_blackout_window(1, 23, 1));
        assert!(!is_in_blackout_window(22, 23, 1));
    }

    #[test]
    fn test_hourly_blackout_before_and_after() {
        // 10 min before (:50..:59) and 10 min after (:00..:09)
        assert!(!is_in_hourly_blackout(49, 10, 10));
        assert!(is_in_hourly_blackout(50, 10, 10));
        assert!(is_in_hourly_blackout(59, 10, 10));
        assert!(is_in_hourly_blackout(0, 10, 10));
        assert!(is_in_hourly_blackout(9, 10, 10));
        assert!(!is_in_hourly_blackout(10, 10, 10));
        assert!(!is_in_hourly_blackout(30, 10, 10));
        // Only before or only after
        assert!(is_in_hourly_blackout(55, 5, 0));
        assert!(!is_in_hourly_blackout(0, 5, 0));
        assert!(is_in_hourly_blackout(4, 0, 5));
        assert!(!is_in_hourly_blackout(59, 0, 5));
    }

    fn kst(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<FixedOffset> {
        FixedOffset::east_opt(9 * 3600).unwrap().with_ymd_and_hms(y, m, d, h, min, s).unwrap()
    }

    #[test]
    fn test_skips_in_hourly_blackout() {
        let cfg = SyncConfig {
            blackout_enabled: false,
            hourly_blackout_enabled: true,
            hourly_blackout_before_min: 10,
            hourly_blackout_after_min: 10,
            ..Default::default()
        };
        let now_before = kst(2026, 12, 20, 14, 52, 0);
        let res1 = run_sync_with_hooks(&cfg, false, false, now_before, |_| panic!("must not query"), |_| Ok(()), None);
        assert_eq!(res1.status, SyncStatus::SkippedBlackout);

        let now_after = kst(2026, 12, 20, 15, 5, 0);
        let res2 = run_sync_with_hooks(&cfg, false, false, now_after, |_| panic!("must not query"), |_| Ok(()), None);
        assert_eq!(res2.status, SyncStatus::SkippedBlackout);
    }

    #[test]
    fn test_manual_fixed_timezone_blackout() {
        // UTC+00:00 at 23:30 should trigger 23~01 blackout even if local machine is KST (08:30)
        let utc_offset = FixedOffset::east_opt(0).unwrap();
        let now_utc = utc_offset.with_ymd_and_hms(2026, 12, 20, 23, 30, 0).unwrap();
        let cfg = SyncConfig {
            timezone_mode: crate::config::TimezoneMode::FixedOffset,
            timezone_offset_min: 0,
            blackout_enabled: true,
            blackout_start_hour: 23,
            blackout_end_hour: 1,
            ..Default::default()
        };
        let res = run_sync_with_hooks(&cfg, false, false, now_utc, |_| panic!("must not query"), |_| Ok(()), None);
        assert_eq!(res.status, SyncStatus::SkippedBlackout);
        assert!(res.message.contains("UTC+00:00"));
    }

    #[test]
    fn test_time_only_ignores_rolled_over_date() {
        let local_utc = Utc.with_ymd_and_hms(2026, 12, 20, 6, 30, 0).unwrap();
        let server_utc = local_utc - ChronoDuration::seconds(1024 * SECONDS_PER_WEEK) + ChronoDuration::milliseconds(350);
        let sample = make_sample(local_utc, server_utc, 10.0);
        let cfg = SyncConfig { sync_mode: SyncMode::TimeOnly, ..Default::default() };
        let (_, target_utc, eff_ms) = compute_sync_plan(&sample, &cfg);
        assert!((eff_ms - 350.0).abs() < 1.0);
        assert_eq!(target_utc.year(), 2026);
    }

    #[test]
    fn test_midnight_wrap_normalization() {
        assert!((normalize_time_of_day_offset_sec(-86397.0) - 3.0).abs() < 0.01);
        assert!((normalize_time_of_day_offset_sec(86397.0) + 3.0).abs() < 0.01);
    }

    #[test]
    fn test_rollover_full_restores_date_and_leap_offset() {
        let local_utc = Utc.with_ymd_and_hms(2026, 12, 20, 6, 30, 0).unwrap();
        let server_utc = local_utc - ChronoDuration::seconds(1024 * SECONDS_PER_WEEK) - ChronoDuration::milliseconds(1500);
        let sample = make_sample(local_utc, server_utc, 10.0);
        let cfg = SyncConfig {
            sync_mode: SyncMode::RolloverFull,
            rollover_weeks: 1024,
            manual_offset_ms: 2000.0,
            ..Default::default()
        };
        let (_, target_utc, eff_ms) = compute_sync_plan(&sample, &cfg);
        assert!((eff_ms - 500.0).abs() < 1.0);
        assert_eq!(target_utc.year(), 2026);
    }

    #[test]
    fn test_blocks_huge_offset() {
        let local_utc = Utc.with_ymd_and_hms(2026, 12, 20, 6, 30, 0).unwrap();
        let server_utc = local_utc + ChronoDuration::hours(2);
        let sample = make_sample(local_utc, server_utc, 10.0);
        let cfg = SyncConfig { max_offset_ms: 600_000.0, ..Default::default() };
        let now_ref = kst(2026, 12, 20, 15, 30, 0);
        let res = run_sync_with_hooks(&cfg, false, false, now_ref, |_| Ok(sample), |_| Ok(()), None);
        assert_eq!(res.status, SyncStatus::BlockedThreshold);
        assert!(!res.applied);
    }

    #[test]
    fn test_skips_in_blackout() {
        let cfg = SyncConfig { blackout_enabled: true, blackout_start_hour: 23, blackout_end_hour: 1, ..Default::default() };
        let now_ref = kst(2026, 12, 20, 23, 15, 0);
        let res = run_sync_with_hooks(&cfg, false, false, now_ref, |_| panic!("must not query"), |_| Ok(()), None);
        assert_eq!(res.status, SyncStatus::SkippedBlackout);
    }

    #[test]
    fn test_deadband_skips_tiny_offset() {
        let local_utc = Utc.with_ymd_and_hms(2026, 12, 20, 6, 30, 0).unwrap();
        let server_utc = local_utc + ChronoDuration::milliseconds(5);
        let sample = make_sample(local_utc, server_utc, 10.0);
        let cfg = SyncConfig { min_offset_ms: 20.0, ..Default::default() };
        let now_ref = kst(2026, 12, 20, 15, 30, 0);
        let res = run_sync_with_hooks(&cfg, false, false, now_ref, |_| Ok(sample), |_| Ok(()), None);
        assert_eq!(res.status, SyncStatus::SkippedDeadband);
        assert!(!res.applied);
    }

    #[test]
    fn test_normal_mode_syncs_full_date_and_time() {
        let local_utc = Utc.with_ymd_and_hms(2026, 12, 20, 6, 30, 0).unwrap();
        let server_utc = local_utc + ChronoDuration::milliseconds(250);
        let sample = make_sample(local_utc, server_utc, 8.0);
        let cfg = SyncConfig { sync_mode: SyncMode::Normal, ..Default::default() };
        let (_, target_utc, eff_ms) = compute_sync_plan(&sample, &cfg);
        assert!((eff_ms - 250.0).abs() < 1.0);
        assert_eq!(target_utc.year(), 2026);
    }

    #[test]
    fn test_applies_valid_offset() {
        let local_utc = Utc.with_ymd_and_hms(2026, 12, 20, 6, 30, 0).unwrap();
        let server_utc = local_utc - ChronoDuration::seconds(1024 * SECONDS_PER_WEEK) + ChronoDuration::milliseconds(420);
        let sample = make_sample(local_utc, server_utc, 10.0);
        let cfg = SyncConfig {
            sync_mode: SyncMode::TimeOnly,
            min_offset_ms: 20.0,
            max_offset_ms: 600_000.0,
            ..Default::default()
        };
        let now_ref = kst(2026, 12, 20, 15, 30, 0);
        let mut applied_count = 0;
        let res = run_sync_with_hooks(&cfg, false, false, now_ref, |_| Ok(sample), |_| { applied_count += 1; Ok(()) }, None);
        assert_eq!(res.status, SyncStatus::Synced);
        assert!(res.applied);
        assert_eq!(applied_count, 1);
    }
}
