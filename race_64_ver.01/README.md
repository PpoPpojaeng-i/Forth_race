# ued_race: UED 가상 종족 플러그인

엔진에는 UED를 테란으로 넘기고, UED 선택 정보는 플러그인이 따로 받아 시작 유닛을 UED 유닛으로 바꿉니다.

## 구성

| 파일 | 역할 |
| --- | --- |
| `GameLobbyPanel.js` | 로비 UI. UED를 고르면 엔진에는 `Terran`, 플러그인에는 `RequestSubRace`를 보냄 |
| `src/lib.rs` | samase 플러그인. 로비 메시지 가로채기, 게임 명령 동기화, 시작 유닛 변환 |

## 빌드

소스 하나로 32비트와 64비트를 모두 빌드합니다. 쓰는 samase에 맞는 쪽을 고르세요.

```
# 64비트 samase
rustup target add x86_64-pc-windows-msvc
cargo build --release --target x86_64-pc-windows-msvc

# 32비트 samase
rustup target add i686-pc-windows-msvc
cargo build --release --target i686-pc-windows-msvc
```

결과물 `target/<대상>/release/ued_race.dll`을 samase 플러그인으로 불러오세요.
32비트 samase에 64비트 DLL을 넣으면(또는 그 반대) 불러오지 못합니다.

32비트에서 달라지는 부분은 코드가 알아서 처리합니다.
- 구조체 레이아웃(유닛, 게임): bw_dat가 대상에 맞춰 바꿉니다.
- 함수 호출 규약: samase가 32비트 원본 함수(thiscall 등)를 cdecl로 감싸서 줍니다.
- 로비 메시지 메모리 탐색: 포인터 크기(4바이트 / 8바이트)와 주소 범위를 대상에 맞춥니다.

1.16.1(samase_shim)에서는 웹 로비가 없어서 로비의 UED 선택이 동작하지 않습니다.
bw_dat가 Rust 2024 에디션이라 Rust 1.85 이상이 필요합니다.

## 먼저 바꿀 것

`src/lib.rs` 맨 위의 설정값입니다.

- `UED_WORKER`, `UED_BASE`: dat로 만든 UED 일꾼과 본진의 유닛 ID. 기본값은 SCV와 커맨드 센터라서, 그대로 두면 변환 없이 채팅 메시지만 나옵니다. 연결이 되는지 시험할 때는 이 상태로 두세요.
- `UED_CMD`: 게임 명령 번호(기본 0xE7). 다른 플러그인과 겹치면 바꾸세요.

## 로그

`log` 크레이트로 `ued_race.log`에 기록합니다.

**위치** (앞에서부터 쓸 수 있는 곳)
1. 플러그인 DLL과 같은 폴더
2. 사용자 임시 폴더 (Win+R → `%TEMP%`). 게임이나 DLL이 Program Files 안에 있으면 이쪽에 생깁니다.

실제 경로는 로그 첫 줄(`log file: ...`)과, 디버그 빌드에서 게임 시작 때 채팅창(`[UED] log: ...`)에 나옵니다.

**수준**
- 디버그 빌드: debug 이상 (로비 메시지 하나하나까지)
- 릴리스 빌드: info 이상 (주요 단계만)
- 환경 변수 `UED_LOG=trace|debug|info|warn|error|off`로 바꿀 수 있습니다.

게임이 실행될 때마다 `===== ued_race session start =====` 줄로 구분되고, 플러그인이 죽으면 직전에 `PANIC` / `FATAL` 줄을 남깁니다.

**주요 줄**
| 줄 | 의미 |
| --- | --- |
| `plugin loaded: ...` | 플러그인 로드됨 (버전, 32/64비트, 빌드 종류) |
| `hook ...: ok / FAILED` | 각 훅 설치 결과 |
| `lobby: RequestSubRace -> wants_ued=...` | 로비에서 UED 선택 감지 |
| `game start: ... wants_ued=...` | 게임 시작 시 상태 |
| `sent UED command ...` | 게임 명령 전송 |
| `command received / rejected ...` | 명령 수신 또는 거부 이유 |
| `convert player ...: scanned= own= scv= cc= targets=` | 유닛 변환 대상 |

## 알려진 한계

- 다른 플레이어 화면에는 로비에서 "테란"으로 보입니다. 게임 시작 후에는 모두에게 UED 유닛이 보입니다.
- UED는 내 슬롯에서만 고를 수 있습니다. 방장이 컴퓨터 슬롯에 UED를 지정하는 기능은 아직 없습니다.
- 엔진 쪽 인구수, 콘솔 UI, 음성은 테란 것을 씁니다.
- 본진을 크기가 다른 건물로 변환하면 배치가 어색할 수 있어요. 커맨드 센터와 같은 크기를 권장합니다.
- 실제 samase_plugin API에 맞춰 64비트 타입 검사는 통과했습니다. bw_dat와 windows-sys는 작성 환경에서 받을 수 없어 대체 코드로 검사했고, 32비트 대상은 검사하지 못했습니다. 빌드 에러가 나면 메시지를 보내주세요.
