use chrono::{DateTime, Utc};
use std::net::{ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const NTP_DELTA: f64 = 2_208_988_800.0; // Seconds between 1900-01-01 and 1970-01-01
const NTP_PACKET_SIZE: usize = 48;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct NtpSample {
    pub server: String,
    pub port: u16,
    pub stratum: u8,
    pub leap_indicator: u8,
    pub version: u8,
    pub mode: u8,
    pub t4_unix: f64,
    pub rtt_ms: f64,
    pub raw_offset_ms: f64,
}

impl NtpSample {
    pub fn server_utc_at_t4(&self) -> DateTime<Utc> {
        unix_secs_to_utc(self.t4_unix + self.raw_offset_ms / 1000.0)
    }

    pub fn local_utc_at_t4(&self) -> DateTime<Utc> {
        unix_secs_to_utc(self.t4_unix)
    }
}

pub fn unix_secs_to_utc(ts: f64) -> DateTime<Utc> {
    let secs = ts.floor() as i64;
    let nsecs = ((ts - ts.floor()) * 1_000_000_000.0).clamp(0.0, 999_999_999.0) as u32;
    DateTime::<Utc>::from_timestamp(secs, nsecs).unwrap_or_else(Utc::now)
}

fn unix_to_ntp(ts: f64) -> (u32, u32) {
    let ntp_ts = ts + NTP_DELTA;
    let sec = ntp_ts.floor();
    let frac = ((ntp_ts - sec) * (4_294_967_296.0)) as u64;
    ((sec as u64 & 0xFFFF_FFFF) as u32, (frac & 0xFFFF_FFFF) as u32)
}

fn ntp_to_unix(sec: u32, frac: u32) -> f64 {
    (f64::from(sec) + f64::from(frac) / 4_294_967_296.0) - NTP_DELTA
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn is_network_down_error(err: &std::io::Error) -> bool {
    // Windows Winsock error codes: WSAENETDOWN(10050), WSAENETUNREACH(10051), WSAEHOSTUNREACH(10065)
    matches!(err.raw_os_error(), Some(10050 | 10051 | 10065))
}

#[derive(Debug)]
struct SampleQueryErr {
    message: String,
    network_down: bool,
}

fn query_ntp_once_addr_inner(
    server: &str,
    port: u16,
    addr: std::net::SocketAddr,
    version: u8,
    timeout_sec: f64,
) -> Result<NtpSample, SampleQueryErr> {
    let bind_addr = if addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let sock = UdpSocket::bind(bind_addr).map_err(|e| SampleQueryErr {
        network_down: is_network_down_error(&e),
        message: format!("UDP 소켓 생성 실패: {e}"),
    })?;
    let timeout = Duration::from_secs_f64(timeout_sec.clamp(0.5, 30.0));
    sock.set_read_timeout(Some(timeout)).map_err(|e| SampleQueryErr {
        network_down: false,
        message: format!("소켓 타임아웃 설정 실패: {e}"),
    })?;
    sock.set_write_timeout(Some(timeout)).map_err(|e| SampleQueryErr {
        network_down: false,
        message: format!("소켓 타임아웃 설정 실패: {e}"),
    })?;

    let mut packet = [0u8; NTP_PACKET_SIZE];
    packet[0] = ((version & 0x07) << 3) | 3; // LI=0, VN=version, Mode=3 (Client)

    let t1_wall = now_unix_secs();
    let t1_mono = Instant::now();
    let (tx_sec, tx_frac) = unix_to_ntp(t1_wall);
    packet[40..44].copy_from_slice(&tx_sec.to_be_bytes());
    packet[44..48].copy_from_slice(&tx_frac.to_be_bytes());

    sock.send_to(&packet, addr).map_err(|e| SampleQueryErr {
        network_down: is_network_down_error(&e),
        message: format!("NTP 전송 실패 ({server}:{port}): {e}"),
    })?;

    let mut buf = [0u8; 1024];
    let (n, _) = sock.recv_from(&mut buf).map_err(|e| {
        let msg = if e.kind() == std::io::ErrorKind::TimedOut || e.kind() == std::io::ErrorKind::WouldBlock {
            format!("NTP 응답 시간 초과 ({server}:{port}, {timeout_sec:.1}s)")
        } else {
            format!("NTP 네트워크 오류 ({server}:{port}): {e}")
        };
        SampleQueryErr {
            network_down: is_network_down_error(&e),
            message: msg,
        }
    })?;
    let elapsed = t1_mono.elapsed().as_secs_f64();
    let t4_wall = t1_wall + elapsed;

    if n < NTP_PACKET_SIZE {
        return Err(SampleQueryErr {
            network_down: false,
            message: format!("잘못된 NTP 패킷 크기: {n} bytes"),
        });
    }

    let first = buf[0];
    let leap_indicator = (first >> 6) & 0x03;
    let resp_version = (first >> 3) & 0x07;
    let resp_mode = first & 0x07;
    let stratum = buf[1];

    if resp_mode != 4 && resp_mode != 5 {
        return Err(SampleQueryErr {
            network_down: false,
            message: format!("예상치 못한 NTP 응답 모드: {resp_mode}"),
        });
    }

    let recv_sec = u32::from_be_bytes([buf[32], buf[33], buf[34], buf[35]]);
    let recv_frac = u32::from_be_bytes([buf[36], buf[37], buf[38], buf[39]]);
    let tx_sec_resp = u32::from_be_bytes([buf[40], buf[41], buf[42], buf[43]]);
    let tx_frac_resp = u32::from_be_bytes([buf[44], buf[45], buf[46], buf[47]]);

    if tx_sec_resp == 0 && tx_frac_resp == 0 {
        return Err(SampleQueryErr {
            network_down: false,
            message: "NTP 서버 전송 시각이 0입니다.".to_string(),
        });
    }

    let t2 = if recv_sec != 0 {
        ntp_to_unix(recv_sec, recv_frac)
    } else {
        ntp_to_unix(tx_sec_resp, tx_frac_resp)
    };
    let t3 = ntp_to_unix(tx_sec_resp, tx_frac_resp);

    let mut rtt_sec = (t4_wall - t1_wall) - (t3 - t2);
    if rtt_sec < 0.0 {
        rtt_sec = (t4_wall - t1_wall).max(0.0);
    }
    let raw_offset_sec = ((t2 - t1_wall) + (t3 - t4_wall)) / 2.0;

    Ok(NtpSample {
        server: server.to_string(),
        port,
        stratum,
        leap_indicator,
        version: resp_version,
        mode: resp_mode,
        t4_unix: t4_wall,
        rtt_ms: rtt_sec * 1000.0,
        raw_offset_ms: raw_offset_sec * 1000.0,
    })
}

pub fn query_ntp_best(
    server: &str,
    port: u16,
    version: u8,
    timeout_sec: f64,
    samples: usize,
) -> Result<NtpSample, String> {
    // Resolve fresh on every sync cycle so DNS/NIC recovery works automatically after boot or cable replug
    let target_str = format!("{server}:{port}");
    let addr = target_str
        .to_socket_addrs()
        .map_err(|e| format!("DNS/주소 확인 실패 ({server}): {e}"))?
        .next()
        .ok_or_else(|| format!("서버 주소를 확인할 수 없습니다: {server}"))?;

    let count = samples.max(1);
    let mut best: Option<NtpSample> = None;
    let mut last_err: Option<String> = None;

    for i in 0..count {
        match query_ntp_once_addr_inner(server, port, addr, version, timeout_sec) {
            Ok(sample) => {
                let replace = match &best {
                    Some(b) => sample.rtt_ms < b.rtt_ms,
                    None => true,
                };
                if replace {
                    best = Some(sample);
                }
            }
            Err(e) => {
                let net_down = e.network_down;
                last_err = Some(e.message);
                // Abort remaining samples immediately if OS reports NIC/network unreachable
                if net_down {
                    break;
                }
            }
        }
        if i + 1 < count {
            // 250ms spacing avoids burst rate-limiting on embedded GPS NTP servers
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    best.ok_or_else(|| last_err.unwrap_or_else(|| "NTP 서버로부터 응답을 받지 못했습니다.".to_string()))
}
