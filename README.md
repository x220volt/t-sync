# T-Sync (Rust Edition)

GPS 주차 롤오버(WNRO, Week Number Rollover)로 인해 날짜가 과거로 돌아간 구형 NTP/GPS 서버(예: Masterclock NTP100-GPS 등)에서도 안전하게 Windows 시간을 동기화할 수 있는 **단일 실행 파일(.exe) Windows 시스템 트레이 NTP 클라이언트**입니다.

## 주요 기능

- **3가지 동기화 모드**
  - **표준 모드 (`Normal`, 기본값)**: 보정 없이 NTP 서버의 날짜+시간 그대로 동기화
  - **시간만 싱크 (`TimeOnly`)**: 서버의 년/월/일을 무시하고 RTT 보정된 시:분:초 오차만 `ms` 단위로 동기화
  - **GPS 롤오버 오프셋 보정 (`RolloverFull`)**: 설정한 주차(기본 `1024주 = 7168일`)와 추가 수동 오프셋(윤초 보정 등 `ms`)을 더해 **년월일+시간 모두** 정상 복구하여 동기화
- **자정 버그 회피**: 기본 `23:00 ~ 01:00`(로컬 시각 기준) 자동 동기화 제외 (시간대 변경 및 ON/OFF 가능)
- **안전장치**:
  - 최대 허용 오차 초과 시 동기화 차단 (기본 `±600,000 ms` = 10분)
  - 연도 범위 검증 (`2020 ~ 2099`)
  - Deadband (`20 ms` 미만 미세 오차 변경 생략)
  - 최대 허용 RTT 제한 (`1,000 ms`)
  - 비정상 NTP 플래그(`LI=3`, `Stratum=0/16`) 허용 옵션
  - **Dry-Run 모드** (Windows 시간을 건드리지 않고 오차 `ms` 측정·로깅만 수행, 대시보드·트레이 색상 구분)
- **Windows 트레이 & 운영 편의**:
  - 외부 DLL 의존성 없는 **단일 네이티브 바이너리 (`~3.4 MB`)**
  - 실행 시 자동 관리자 권한 상승(UAC), 중복 실행 방지(Mutex), `w32time` 서비스 실행 감지
  - 작업 스케줄러 기반 부팅 시 최고 권한 자동 실행 등록/해제 (`--minimized`)
  - 설정(`config.json`) 및 크기 제한 로테이션 로그(`t_sync.log`, 기본 `2 MB × 3개`)는 `%APPDATA%\T-Sync-Rust\`에 저장

## 빌드 및 테스트

```powershell
# 단위 테스트
cargo test

# 릴리즈 단일 바이너리 빌드 -> target\release\T-Sync-Rust.exe
cargo build --release
```

## 실행 옵션

- `T-Sync-Rust.exe`: 기본 실행 (UAC 권한 상승 후 대시보드 표시)
- `T-Sync-Rust.exe --minimized`: 시스템 트레이로 최소화 시작
- `T-Sync-Rust.exe --no-elevate`: 관리자 권한 상승 없이 측정 전용 모드로 실행
