use crate::config::{SyncConfig, SyncMode, TimeSource};
use crate::ntp_client::NtpSample;
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use std::ffi::OsStr;
use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Devices::Communication::{
    GetCommState, PurgeComm, SetCommState, SetCommTimeouts, COMMTIMEOUTS, DCB, NOPARITY,
    ONESTOPBIT, PURGE_RXCLEAR,
};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct ParsedNmeaTime {
    pub sentence_type: String,
    pub utc: DateTime<Utc>,
    pub valid_fix: bool,
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// Validate NMEA-0183 XOR checksum if `*XX` is present and return payload without `$` and `*XX`.
fn strip_and_verify_nmea(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let dollar_idx = trimmed.find('$')?;
    let body_all = &trimmed[dollar_idx + 1..];

    if let Some(star_idx) = body_all.find('*') {
        let payload = &body_all[..star_idx];
        let hex = body_all.get(star_idx + 1..star_idx + 3)?;
        let expected = u8::from_str_radix(hex, 16).ok()?;
        let computed = payload.bytes().fold(0u8, |acc, b| acc ^ b);
        if computed != expected {
            return None;
        }
        Some(payload)
    } else {
        Some(body_all)
    }
}

fn parse_nmea_hms(field: &str) -> Option<NaiveTime> {
    let f = field.trim();
    if f.len() < 6 {
        return None;
    }
    let hh: u32 = f.get(0..2)?.parse().ok()?;
    let mm: u32 = f.get(2..4)?.parse().ok()?;
    let ss: u32 = f.get(4..6)?.parse().ok()?;
    let nanos: u32 = if let Some(dot) = f.find('.') {
        let frac = &f[dot + 1..];
        let digits: String = frac.chars().take(9).filter(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            0
        } else {
            let padded = format!("{digits:0<9}");
            padded.parse().unwrap_or(0)
        }
    } else {
        0
    };
    NaiveTime::from_hms_nano_opt(hh, mm, ss, nanos)
}

/// Parse an NMEA-0183 sentence (`$xxZDA`, `$xxRMC`, or `$xxGGA` when `allow_time_only_gga` is true).
pub fn parse_nmea_sentence(
    raw: &str,
    require_valid_fix: bool,
    allow_time_only_gga: bool,
) -> Option<ParsedNmeaTime> {
    let payload = strip_and_verify_nmea(raw)?;
    let fields: Vec<&str> = payload.split(',').collect();
    if fields.len() < 5 {
        return None;
    }

    let talker_msg = fields[0].to_ascii_uppercase();
    let msg_type = if talker_msg.len() >= 3 {
        &talker_msg[talker_msg.len() - 3..]
    } else {
        return None;
    };

    match msg_type {
        "ZDA" => {
            // $GPZDA,hhmmss.ss,dd,mm,yyyy,ltzh,ltzm*CS
            if fields.len() < 5 {
                return None;
            }
            let time = parse_nmea_hms(fields[1])?;
            let day: u32 = fields[2].trim().parse().ok()?;
            let month: u32 = fields[3].trim().parse().ok()?;
            let year: i32 = fields[4].trim().parse().ok()?;
            let date = NaiveDate::from_ymd_opt(year, month, day)?;
            let dt = NaiveDateTime::new(date, time).and_utc();
            Some(ParsedNmeaTime {
                sentence_type: format!("${talker_msg}"),
                utc: dt,
                valid_fix: true,
            })
        }
        "RMC" => {
            // $GPRMC,hhmmss.ss,A/V,lat,N,lon,E,spd,cog,ddmmyy,...*CS
            if fields.len() < 10 {
                return None;
            }
            let status = fields[2].trim().to_ascii_uppercase();
            let valid_fix = status == "A";
            if require_valid_fix && !valid_fix {
                return None;
            }
            let time = parse_nmea_hms(fields[1])?;
            let dstr = fields[9].trim();
            if dstr.len() != 6 {
                return None;
            }
            let day: u32 = dstr.get(0..2)?.parse().ok()?;
            let month: u32 = dstr.get(2..4)?.parse().ok()?;
            let yy: i32 = dstr.get(4..6)?.parse().ok()?;
            // Map 2-digit NMEA year: 80..99 -> 1980..1999, 00..79 -> 2000..2079
            let year = if yy >= 80 { 1900 + yy } else { 2000 + yy };
            let date = NaiveDate::from_ymd_opt(year, month, day)?;
            let dt = NaiveDateTime::new(date, time).and_utc();
            Some(ParsedNmeaTime {
                sentence_type: format!("${talker_msg}"),
                utc: dt,
                valid_fix,
            })
        }
        "GGA" if allow_time_only_gga => {
            // $GPGGA,hhmmss.ss,lat,N,lon,E,fix_quality,...*CS
            if fields.len() < 7 {
                return None;
            }
            let fix_q: u32 = fields[6].trim().parse().unwrap_or(0);
            let valid_fix = fix_q >= 1;
            if require_valid_fix && !valid_fix {
                return None;
            }
            let time = parse_nmea_hms(fields[1])?;
            let today = Utc::now().date_naive();
            let dt = NaiveDateTime::new(today, time).and_utc();
            Some(ParsedNmeaTime {
                sentence_type: format!("${talker_msg}"),
                utc: dt,
                valid_fix,
            })
        }
        _ => None,
    }
}

fn parsed_to_sample(source_label: String, port: u16, parsed: ParsedNmeaTime, rx_unix: f64) -> NtpSample {
    let nmea_unix =
        parsed.utc.timestamp() as f64 + (parsed.utc.timestamp_subsec_nanos() as f64 / 1e9);
    let raw_offset_ms = (nmea_unix - rx_unix) * 1000.0;
    NtpSample {
        server: format!("{source_label} ({})", parsed.sentence_type),
        port,
        stratum: 1,
        leap_indicator: if parsed.valid_fix { 0 } else { 3 },
        version: 0,
        mode: 0,
        t4_unix: rx_unix,
        rtt_ms: 0.0,
        raw_offset_ms,
    }
}

struct SerialHandle(HANDLE);

impl Drop for SerialHandle {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn read_nmea_serial(config: &SyncConfig) -> Result<NtpSample, String> {
    let port_name = config.nmea_com_port.trim().to_uppercase();
    let dev_path = format!("\\\\.\\{port_name}");
    let dev_w = to_wide(&dev_path);

    let handle = unsafe {
        CreateFileW(
            dev_w.as_ptr(),
            GENERIC_READ,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };

    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        let err = unsafe { GetLastError() };
        return Err(format!(
            "시리얼 포트 열기 실패 ({port_name}, WinError {err}) - 포트 번호 및 점유 여부를 확인하세요."
        ));
    }
    let _serial = SerialHandle(handle);

    // Configure baud rate & 8N1
    let mut dcb: DCB = unsafe { std::mem::zeroed() };
    dcb.DCBlength = std::mem::size_of::<DCB>() as u32;
    if unsafe { GetCommState(handle, &mut dcb) } == 0 {
        let err = unsafe { GetLastError() };
        return Err(format!("시리얼 포트 상태 조회 실패 ({port_name}, WinError {err})"));
    }
    dcb.BaudRate = config.nmea_baud_rate;
    dcb.ByteSize = 8;
    dcb.Parity = NOPARITY;
    dcb.StopBits = ONESTOPBIT;
    if unsafe { SetCommState(handle, &dcb) } == 0 {
        let err = unsafe { GetLastError() };
        return Err(format!(
            "시리얼 보드레이트 설정 실패 ({port_name} @ {} bps, WinError {err})",
            config.nmea_baud_rate
        ));
    }

    let timeouts = COMMTIMEOUTS {
        ReadIntervalTimeout: 50,
        ReadTotalTimeoutMultiplier: 0,
        ReadTotalTimeoutConstant: 200,
        WriteTotalTimeoutMultiplier: 0,
        WriteTotalTimeoutConstant: 200,
    };
    unsafe {
        SetCommTimeouts(handle, &timeouts);
        // Flush any old buffered NMEA sentences so we only read a fresh timestamp
        PurgeComm(handle, PURGE_RXCLEAR);
    }

    let deadline = Instant::now() + Duration::from_secs_f64(config.timeout_sec.clamp(1.0, 30.0));
    let allow_gga = config.sync_mode == SyncMode::TimeOnly;
    let mut line_buf = Vec::<u8>::with_capacity(128);
    let mut sentence_rx_unix = now_unix_secs();
    let mut seen_any_sentence = false;
    let mut chunk = [0u8; 64];

    while Instant::now() < deadline {
        let mut bytes_read: u32 = 0;
        let ok = unsafe {
            ReadFile(
                handle,
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                &mut bytes_read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            return Err(format!("시리얼 읽기 오류 ({port_name}, WinError {err})"));
        }
        if bytes_read == 0 {
            continue;
        }
        let chunk_rx = now_unix_secs();
        for &b in &chunk[..bytes_read as usize] {
            if b == b'$' {
                line_buf.clear();
                line_buf.push(b);
                sentence_rx_unix = chunk_rx;
            } else if b == b'\n' || b == b'\r' {
                if !line_buf.is_empty() {
                    if let Ok(text) = std::str::from_utf8(&line_buf) {
                        if text.starts_with('$') {
                            seen_any_sentence = true;
                        }
                        if let Some(parsed) = parse_nmea_sentence(
                            text,
                            config.nmea_require_valid_fix,
                            allow_gga,
                        ) {
                            let label = format!("{port_name}@{}", config.nmea_baud_rate);
                            return Ok(parsed_to_sample(label, 0, parsed, sentence_rx_unix));
                        }
                    }
                    line_buf.clear();
                }
            } else if line_buf.len() < 256 {
                line_buf.push(b);
            }
        }
    }

    if seen_any_sentence {
        Err(format!(
            "NMEA 데이터는 수신되었으나 유효한 시간 문장($ZDA/$RMC{})을 찾지 못했습니다 ({port_name}, Fix 상태 확인).",
            if allow_gga { "/$GGA" } else { "" }
        ))
    } else {
        Err(format!(
            "시리얼 NMEA 응답 시간 초과 ({port_name} @ {} bps, {:.1}s) - 케이블/보드레이트를 확인하세요.",
            config.nmea_baud_rate, config.timeout_sec
        ))
    }
}

fn read_nmea_tcp(config: &SyncConfig) -> Result<NtpSample, String> {
    let target = format!("{}:{}", config.nmea_tcp_host, config.nmea_tcp_port);
    let addr = target
        .to_socket_addrs()
        .map_err(|e| format!("NMEA TCP 주소 확인 실패 ({target}): {e}"))?
        .next()
        .ok_or_else(|| format!("NMEA TCP 주소를 찾을 수 없습니다: {target}"))?;

    let timeout = Duration::from_secs_f64(config.timeout_sec.clamp(1.0, 30.0));
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("NMEA TCP 연결 실패 ({target}): {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));

    let deadline = Instant::now() + timeout;
    let allow_gga = config.sync_mode == SyncMode::TimeOnly;
    let mut line_buf = Vec::<u8>::with_capacity(128);
    let mut sentence_rx_unix = now_unix_secs();
    let mut seen_any = false;
    let mut chunk = [0u8; 256];

    while Instant::now() < deadline {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let chunk_rx = now_unix_secs();
                for &b in &chunk[..n] {
                    if b == b'$' {
                        line_buf.clear();
                        line_buf.push(b);
                        sentence_rx_unix = chunk_rx;
                    } else if b == b'\n' || b == b'\r' {
                        if !line_buf.is_empty() {
                            if let Ok(text) = std::str::from_utf8(&line_buf) {
                                if text.starts_with('$') {
                                    seen_any = true;
                                }
                                if let Some(parsed) = parse_nmea_sentence(
                                    text,
                                    config.nmea_require_valid_fix,
                                    allow_gga,
                                ) {
                                    return Ok(parsed_to_sample(
                                        target,
                                        config.nmea_tcp_port,
                                        parsed,
                                        sentence_rx_unix,
                                    ));
                                }
                            }
                            line_buf.clear();
                        }
                    } else if line_buf.len() < 256 {
                        line_buf.push(b);
                    }
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(e) => return Err(format!("NMEA TCP 읽기 오류 ({target}): {e}")),
        }
    }

    if seen_any {
        Err(format!("NMEA TCP 수신됨({target}), 그러나 유효한 시간 문장($ZDA/$RMC)을 찾지 못했습니다."))
    } else {
        Err(format!("NMEA TCP 응답 시간 초과 ({target}, {:.1}s)", config.timeout_sec))
    }
}

fn read_nmea_udp(config: &SyncConfig) -> Result<NtpSample, String> {
    let bind_addr = format!("0.0.0.0:{}", config.nmea_udp_port);
    let sock = UdpSocket::bind(&bind_addr)
        .map_err(|e| format!("NMEA UDP 포트 바인딩 실패 ({bind_addr}): {e}"))?;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(300)));

    let deadline = Instant::now() + Duration::from_secs_f64(config.timeout_sec.clamp(1.0, 30.0));
    let allow_gga = config.sync_mode == SyncMode::TimeOnly;
    let mut buf = [0u8; 2048];
    let mut seen_any = false;

    while Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                let rx_unix = now_unix_secs();
                if let Ok(text) = std::str::from_utf8(&buf[..n]) {
                    for line in text.lines() {
                        if line.trim_start().starts_with('$') {
                            seen_any = true;
                        }
                        if let Some(parsed) = parse_nmea_sentence(
                            line,
                            config.nmea_require_valid_fix,
                            allow_gga,
                        ) {
                            let label = format!("UDP:{}<-{}", config.nmea_udp_port, src.ip());
                            return Ok(parsed_to_sample(
                                label,
                                config.nmea_udp_port,
                                parsed,
                                rx_unix,
                            ));
                        }
                    }
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(e) => return Err(format!("NMEA UDP 수신 오류 ({bind_addr}): {e}")),
        }
    }

    if seen_any {
        Err(format!("NMEA UDP 패킷 수신됨({bind_addr}), 그러나 유효한 시간 문장($ZDA/$RMC)이 없습니다."))
    } else {
        Err(format!("NMEA UDP 수신 시간 초과 ({bind_addr}, {:.1}s)", config.timeout_sec))
    }
}

pub fn query_nmea(config: &SyncConfig) -> Result<NtpSample, String> {
    match config.time_source {
        TimeSource::NmeaSerial => read_nmea_serial(config),
        TimeSource::NmeaTcp => read_nmea_tcp(config),
        TimeSource::NmeaUdp => read_nmea_udp(config),
        TimeSource::Ntp => Err("NMEA 소스가 선택되지 않았습니다.".to_string()),
    }
}

/// Enumerate active Windows COM ports from HKLM\HARDWARE\DEVICEMAP\SERIALCOMM.
pub fn list_available_com_ports() -> Vec<String> {
    let output = Command::new("reg")
        .args(["query", r"HKLM\HARDWARE\DEVICEMAP\SERIALCOMM"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    let Ok(out) = output else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut ports: Vec<String> = text
        .lines()
        .filter_map(|line| {
            let last = line.split_whitespace().last()?;
            let up = last.to_ascii_uppercase();
            if up.starts_with("COM") && up[3..].chars().all(|c| c.is_ascii_digit()) && up.len() > 3 {
                Some(up)
            } else {
                None
            }
        })
        .collect();

    ports.sort_by_key(|p| p[3..].parse::<u32>().unwrap_or(999));
    ports.dedup();
    ports
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Timelike};

    fn with_checksum(body: &str) -> String {
        let cs = body.bytes().fold(0u8, |acc, b| acc ^ b);
        format!("${body}*{cs:02X}")
    }

    #[test]
    fn test_parse_gpzda_valid() {
        let s = with_checksum("GPZDA,123456.250,22,12,2026,00,00");
        let parsed = parse_nmea_sentence(&s, true, false).expect("valid ZDA");
        assert_eq!(parsed.sentence_type, "$GPZDA");
        assert_eq!(parsed.utc.year(), 2026);
        assert_eq!(parsed.utc.month(), 12);
        assert_eq!(parsed.utc.day(), 22);
        assert_eq!(parsed.utc.hour(), 12);
        assert_eq!(parsed.utc.minute(), 34);
        assert_eq!(parsed.utc.second(), 56);
        assert_eq!(parsed.utc.timestamp_subsec_millis(), 250);
    }

    #[test]
    fn test_parse_gprmc_valid_and_rollover_date() {
        // Rolled-over GPS receiver reporting 2007-05-06
        let s = with_checksum("GPRMC,071520.50,A,3733.90,N,12658.60,E,0.0,0.0,060507,0.0,W");
        let parsed = parse_nmea_sentence(&s, true, false).expect("valid RMC");
        assert_eq!(parsed.sentence_type, "$GPRMC");
        assert!(parsed.valid_fix);
        assert_eq!(parsed.utc.year(), 2007);
        assert_eq!(parsed.utc.month(), 5);
        assert_eq!(parsed.utc.day(), 6);
        assert_eq!(parsed.utc.hour(), 7);
        assert_eq!(parsed.utc.minute(), 15);
        assert_eq!(parsed.utc.second(), 20);
        assert_eq!(parsed.utc.timestamp_subsec_millis(), 500);
    }

    #[test]
    fn test_parse_gprmc_void_fix_filtered() {
        let s = with_checksum("GNRMC,071520.00,V,,,,,,,221226,,,N");
        assert!(parse_nmea_sentence(&s, true, false).is_none());
        let allowed = parse_nmea_sentence(&s, false, false).expect("allowed when require_valid_fix=false");
        assert!(!allowed.valid_fix);
    }

    #[test]
    fn test_bad_checksum_rejected() {
        let s = "$GPZDA,123456.00,22,12,2026,00,00*00";
        assert!(parse_nmea_sentence(s, true, false).is_none());
    }

    #[test]
    fn test_gga_only_allowed_in_time_only_mode() {
        let s = with_checksum("GPGGA,080102.100,3733.90,N,12658.60,E,1,08,0.9,50.0,M,0.0,M,,");
        assert!(parse_nmea_sentence(&s, true, false).is_none());
        let p = parse_nmea_sentence(&s, true, true).expect("GGA allowed in time-only");
        assert_eq!(p.utc.hour(), 8);
        assert_eq!(p.utc.minute(), 1);
        assert_eq!(p.utc.second(), 2);
    }
}
