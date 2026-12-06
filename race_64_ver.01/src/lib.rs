//! UED 가상 종족 samase 플러그인 (스타크래프트 리마스터, 32비트 / 64비트 공용)
//!
//! 빌드 대상에 따라 자동으로 맞춰진다.
//! - 64비트: cargo build --release --target x86_64-pc-windows-msvc
//! - 32비트: cargo build --release --target i686-pc-windows-msvc
//! 32비트와 64비트에서 달라지는 부분은 `#[cfg(target_pointer_width = ...)]`로 표시돼 있다.
//! (구조체 레이아웃은 bw_dat가, 함수 호출 규약은 samase가 맞춰준다.)
//!
//! 흐름
//! 1. 로비 JS가 UED 선택 시 엔진에는 "Terran"을, 플러그인에는 "RequestSubRace"를 보낸다.
//! 2. LobbyScreenOnWebUiMessage 훅이 RequestSubRace를 가로채 "내가 UED를 골랐다"를 기록한다.
//!    이 메시지는 엔진에 넘기지 않는다 (엔진이 모르는 endpoint라서).
//! 3. 게임이 시작되면 각 클라이언트가 자기 UED 여부를 게임 명령(미니맵 핑 0x58에 표시를 넣어서)으로 보낸다.
//!    게임 명령은 모든 클라이언트에서 같은 프레임에 처리되므로 동기화와 리플레이가 유지된다.
//! 4. 명령을 받으면 해당 플레이어의 SCV / 커맨드 센터를 UED 유닛으로 변환한다.

mod json;
mod logger;

use std::ffi::c_void;
use std::mem;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU8, AtomicUsize, Ordering};

use bw_dat::structs::{Game, Player, Unit};
use samase_plugin::{FuncId, PluginApi, VarId};

// ---------------------------------------------------------------------------
// 설정: UED 플레이어에게 게임 시작 시 만들어 줄 유닛
// 위치는 그 플레이어의 시작 위치(맵의 Start Location) 기준 픽셀 거리입니다.
// 시작 위치에는 원래 커맨드 센터(가로 128 x 세로 96 픽셀)가 있으니 겹치지 않게 두세요.
// 원래 SCV / 커맨드 센터는 지우지 않습니다.
// ---------------------------------------------------------------------------
struct Spawn {
    unit_id: u16,
    dx: i32,
    dy: i32,
}

/// 생성 기준점으로 쓸 본진 유닛 ID (커맨드 센터). 못 찾으면 맵 시작 위치를 쓴다.
const BASE_UNIT_ID: u16 = 0x6a;

const UED_SPAWNS: &[Spawn] = &[
    // UED 전용 마커
    Spawn { unit_id: 0xC0, dx: -16, dy: 80 },
];

/// UED 알림은 엔진이 이미 아는 0x58(미니맵 핑, x: i16, y: i16) 명령을 빌려 쓴다.
/// 엔진이 모르는 새 번호(예전 0xE7)를 쓰면 게임을 나갈 때 리플레이 저장에서 멈췄다.
/// 실제 맵에서는 나올 수 없는 좌표를 표시로 써서 진짜 핑과 구별한다.
const PING_CMD: u8 = 0x58;
const PING_CMD_LEN: u32 = 5;
/// x 좌표 표시값 (음수 = 실제 맵 좌표로는 불가능)
const UED_PING_X: i16 = -30001;
/// y 좌표 위 바이트 표시값 ('U')
const UED_PING_Y_HIGH: u8 = b'U';
/// y 좌표 아래 바이트: 이 값이면 "보낸 사람 자신", 아니면 대상 플레이어 번호(컴퓨터)
const TARGET_SELF: u8 = 0xff;
/// 이 프레임 이후에 온 UED 명령은 무시 (게임 도중 종족 변환 방지). 24프레임 ≒ 1초(가장 빠름).
const SEND_DEADLINE_FRAMES: u32 = 24 * 5;

/// 실험용: false로 두면 UED를 골라도 게임 명령을 보내지 않는다 (유닛도 안 생김).
/// 게임 종료 시 멈춤이 이 명령 때문인지 확인할 때 쓴다.
const SEND_UED_COMMAND: bool = true;

/// 실험용: false로 두면 게임 채팅창에 아무것도 띄우지 않는다 ("UED forces have arrived." 포함).
/// 게임 종료 시 멈춤이 채팅창 메시지(print_text) 때문인지 확인할 때 쓴다.
const IN_GAME_CHAT: bool = true;

/// 0x57 = 게임 나가기 명령 (packets 문서 기준)
const LEAVE_GAME_CMD: u32 = 0x57;

const REQUIRED_API_VERSION: u16 = 44;

// ---------------------------------------------------------------------------
// 전역 상태
// ---------------------------------------------------------------------------
static LOCAL_WANTS_UED: AtomicBool = AtomicBool::new(false);
/// 방장이 UED로 정한 컴퓨터 슬롯 (비트 i = 슬롯 i)
static COMPUTER_UED: AtomicU32 = AtomicU32::new(0);
/// 로비 슬롯별 팀 번호 (JS가 보냄). 0 = 팀 없음(섬멸전/자유전), 1~4 = 팀.
/// 로그로 확인: 팀전에서 게임 Player.team 값이 이 번호(로비 팀 순서 + 1)와 같다.
static COMPUTER_UED_TEAM: [AtomicU8; 8] = [const { AtomicU8::new(0) }; 8];
static SENT_THIS_GAME: AtomicBool = AtomicBool::new(false);
static LAST_FRAME: AtomicU32 = AtomicU32::new(u32::MAX);
/// 비트 i = 플레이어 i가 UED로 확정됨
static UED_PLAYERS: AtomicU32 = AtomicU32::new(0);

static GAME: AtomicUsize = AtomicUsize::new(0);
static PLAYERS: AtomicUsize = AtomicUsize::new(0);
/// SC:R 실제 플레이어 색 배열([f32; 4] x N)의 주소.
/// samase의 read_vars는 init 안에서만 부를 수 있으므로, init 때 주소만 받아 둔다.
static RGB_COLORS: AtomicUsize = AtomicUsize::new(0);
static IS_REPLAY: AtomicUsize = AtomicUsize::new(0);
static FIRST_ACTIVE_UNIT: AtomicUsize = AtomicUsize::new(0);
static SEND_COMMAND: AtomicUsize = AtomicUsize::new(0);
static PRINT_TEXT: AtomicUsize = AtomicUsize::new(0);
static CREATE_UNIT: AtomicUsize = AtomicUsize::new(0);
/// 엔진이 시작 유닛을 만들 때 넘긴 skin 정보의 **복사본** (인덱스 = 플레이어).
/// 엔진이 넘기는 skin은 잠깐 쓰고 버리는 임시 메모리(스택)를 가리키므로,
/// 주소를 기억하면 나중에 엉뚱한 내용을 읽게 된다 → 내용을 통째로 복사해 둔다.
const SKIN_COPY_SIZE: usize = 64;
struct SkinStore(std::cell::UnsafeCell<[[u8; SKIN_COPY_SIZE]; 12]>);
// 게임 로직은 한 스레드에서만 돈다.
unsafe impl Sync for SkinStore {}
static SKIN_COPY: SkinStore = SkinStore(std::cell::UnsafeCell::new([[0; SKIN_COPY_SIZE]; 12]));
/// 비트 i = 플레이어 i의 skin 복사본이 있음
static SKIN_VALID: AtomicU32 = AtomicU32::new(0);
static FINISH_UNIT_PRE: AtomicUsize = AtomicUsize::new(0);
static FINISH_UNIT_POST: AtomicUsize = AtomicUsize::new(0);
static CRASH: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

type PtrGetter = unsafe extern "C" fn() -> *mut c_void;
type U32Getter = unsafe extern "C" fn() -> u32;
type SendCommandFn = unsafe extern "C" fn(*const c_void, u32);
type PrintTextFn = unsafe extern "C" fn(*const u8);
// unit_id, x, y, player, skin
type CreateUnitFn = unsafe extern "C" fn(u32, i32, i32, u32, *const u8) -> *mut c_void;
// unit
type FinishUnitFn = unsafe extern "C" fn(*mut c_void);
// FuncId::LobbyScreenOnWebUiMessage: a1 = LobbyScreen *, a2 = JsonValue *
// 반환형은 문서에 없어서 usize로 받아 그대로 돌려준다 (void여도 x64에서는 무해).
type LobbyMsgFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize;

unsafe fn load<T: Copy>(slot: &AtomicUsize) -> Option<T> {
    let v = slot.load(Ordering::Relaxed);
    if v == 0 {
        None
    } else {
        Some(mem::transmute_copy::<usize, T>(&v))
    }
}

unsafe fn fatal(msg: &[u8]) -> ! {
    log::error!("FATAL: {}", String::from_utf8_lossy(msg.strip_suffix(b"\0").unwrap_or(msg)));
    let f = CRASH.load(Ordering::Relaxed);
    if !f.is_null() {
        let f: unsafe extern "C" fn(*const u8) -> ! = mem::transmute(f);
        f(msg.as_ptr());
    }
    std::process::abort();
}

unsafe fn print(msg: &[u8]) {
    if !IN_GAME_CHAT {
        log::debug!("(chat disabled) {}", String::from_utf8_lossy(msg.strip_suffix(b"\0").unwrap_or(msg)));
        return;
    }
    if let Some(f) = load::<PrintTextFn>(&PRINT_TEXT) {
        f(msg.as_ptr());
    }
}

/// 윈도우 메시지 상자 (확인을 누를 때까지 멈춘다)
#[cfg(windows)]
fn show_popup(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let text = wide(text);
    let title = wide("ued_race");
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION);
    }
}
#[cfg(not(windows))]
fn show_popup(_text: &str) {}

/// 디버그 빌드에서만 게임 채팅창에도 "[UED] ..."로 띄운다. (로그 파일에는 항상 따로 기록)
unsafe fn chat(msg: &str) {
    if cfg!(debug_assertions) {
        let mut line = format!("[UED] {}", msg).into_bytes();
        line.retain(|&b| b != 0);
        line.push(0);
        print(&line);
    }
}

// ---------------------------------------------------------------------------
// 진입점
// ---------------------------------------------------------------------------
#[no_mangle]
pub unsafe extern "C" fn samase_plugin_init(api: *const PluginApi) {
    let api = &*api;
    let log_path = logger::init();
    // 디버그 빌드: 플러그인이 로드됐는지 눈으로 확인할 수 있게 팝업을 띄운다.
    if cfg!(debug_assertions) {
        let log_text = match log_path {
            Some(p) => format!("log: {}", p.display()),
            None => "log: (could not create log file)".to_string(),
        };
        show_popup(&format!("ued_race plugin loaded ({}bit)\n{}", PTR_SIZE * 8, log_text));
    }
    CRASH.store(api.crash_with_message as *mut c_void, Ordering::Relaxed);
    if api.version < REQUIRED_API_VERSION {
        fatal(b"ued_race: newer samase is required\0");
    }
    log::info!(
        "plugin loaded: ued_race {} / samase api={} max_func_id={} / {}bit / {} build",
        env!("CARGO_PKG_VERSION"),
        api.version,
        api.max_func_id,
        PTR_SIZE * 8,
        if cfg!(debug_assertions) { "debug" } else { "release" },
    );
    log::info!(
        "config: carrier=ping {:#x} x={} spawns={:?}",
        PING_CMD,
        UED_PING_X,
        UED_SPAWNS.iter().map(|s| (s.unit_id, s.dx, s.dy)).collect::<Vec<_>>()
    );
    // bw_dat의 구조체 레이아웃을 리마스터 기준으로 (64비트에서는 아무 일도 안 함)
    bw_dat::set_is_scr(true);

    let store_ptr = |slot: &AtomicUsize, f: Option<PtrGetter>| {
        slot.store(f.map(|f| f as usize).unwrap_or(0), Ordering::Relaxed)
    };
    store_ptr(&GAME, (api.game)());
    store_ptr(&PLAYERS, (api.players)());
    // 주의: read_vars/load_vars는 init 안에서만 호출 가능 (나중에 부르면 samase panic)
    match read_var_init(api, VarId::RgbColors) {
        Some(addr) => {
            RGB_COLORS.store(addr, Ordering::Relaxed);
            log::debug!("samase var RgbColors: {:#x}", addr);
        }
        None => log::warn!("samase var RgbColors: not available"),
    }
    store_ptr(&FIRST_ACTIVE_UNIT, (api.first_active_unit)());
    IS_REPLAY.store((api.is_replay)().map(|f| f as usize).unwrap_or(0), Ordering::Relaxed);
    SEND_COMMAND.store((api.send_command)().map(|f| f as usize).unwrap_or(0), Ordering::Relaxed);
    PRINT_TEXT.store((api.print_text)().map(|f| f as usize).unwrap_or(0), Ordering::Relaxed);
    CREATE_UNIT.store((api.create_unit)().map(|f| f as usize).unwrap_or(0), Ordering::Relaxed);
    FINISH_UNIT_PRE.store((api.finish_unit_pre)().map(|f| f as usize).unwrap_or(0), Ordering::Relaxed);
    FINISH_UNIT_POST.store((api.finish_unit_post)().map(|f| f as usize).unwrap_or(0), Ordering::Relaxed);
    log::debug!(
        "samase funcs: game={} first_active_unit={} is_replay={} send_command={} print_text={} create_unit={} finish_unit_pre={} finish_unit_post={}",
        GAME.load(Ordering::Relaxed) != 0,
        FIRST_ACTIVE_UNIT.load(Ordering::Relaxed) != 0,
        IS_REPLAY.load(Ordering::Relaxed) != 0,
        SEND_COMMAND.load(Ordering::Relaxed) != 0,
        PRINT_TEXT.load(Ordering::Relaxed) != 0,
        CREATE_UNIT.load(Ordering::Relaxed) != 0,
        FINISH_UNIT_PRE.load(Ordering::Relaxed) != 0,
        FINISH_UNIT_POST.load(Ordering::Relaxed) != 0,
    );
    if GAME.load(Ordering::Relaxed) == 0
        || FIRST_ACTIVE_UNIT.load(Ordering::Relaxed) == 0
        || SEND_COMMAND.load(Ordering::Relaxed) == 0
        || CREATE_UNIT.load(Ordering::Relaxed) == 0
        || FINISH_UNIT_PRE.load(Ordering::Relaxed) == 0
        || FINISH_UNIT_POST.load(Ordering::Relaxed) == 0
    {
        fatal(b"ued_race: samase is missing game / units / send_command / create_unit / finish_unit\0");
    }

    let lobby_id = FuncId::LobbyScreenOnWebUiMessage as u16;
    let lobby_ok = lobby_id < api.max_func_id
        && (api.hook_func)(lobby_id, lobby_msg_hook as *const () as usize) != 0;
    log::debug!("hook LobbyScreenOnWebUiMessage: {}", if lobby_ok { "ok" } else { "FAILED" });
    if !lobby_ok {
        log::error!("hook LobbyScreenOnWebUiMessage FAILED: lobby UED selection will not work");
        (api.warn_unsupported_feature)(b"ued_race: lobby UED selection\0".as_ptr());
    }
    // 길이는 엔진이 알고 있으므로 길이 함수는 넘기지 않는다.
    if (api.hook_ingame_command)(PING_CMD as u32, ping_command_hook, None) == 0 {
        fatal(b"ued_race: couldn't hook minimap ping command\0");
    }
    log::debug!("hook ingame command {:#x} (minimap ping): ok", PING_CMD);
    // 나가기 과정 추적용: 엔진의 원래 처리는 그대로 한다.
    if (api.hook_ingame_command)(LEAVE_GAME_CMD, leave_game_hook, None) == 0 {
        log::warn!("hook leave game command: FAILED");
    }
    if (api.hook_step_objects)(frame_hook, 0) == 0 {
        fatal(b"ued_race: couldn't hook step_objects\0");
    }
    log::debug!("hook step_objects: ok");
    if (api.hook_create_unit)(create_unit_hook) == 0 {
        log::warn!("hook create_unit: FAILED (UED units can't be spawned)");
    } else {
        log::debug!("hook create_unit: ok");
    }
    log::info!("init done");
}

// ---------------------------------------------------------------------------
// 1. 로비: RequestSubRace 가로채기
// ---------------------------------------------------------------------------
unsafe extern "C" fn lobby_msg_hook(
    lobby: *mut c_void,
    json: *mut c_void,
    orig: LobbyMsgFn,
) -> usize {
    // 로비에 있다 = 이전 게임의 skin 정보는 더 이상 쓰지 않는다.
    SKIN_VALID.store(0, Ordering::Relaxed);
    match json::from_bw(json as *const u8) {
        Ok(value) => {
            log::debug!("LOBBY MESSAGE:\n{}", value.pretty(2));
            let endpoint = value.find("endpoint").and_then(|v| v.as_str()).unwrap_or("");
            match endpoint {
                "RequestSubRace" => {
                    let sub_race = value.find("subRace").and_then(|v| v.as_str()).unwrap_or("");
                    let slot = value.find("id").and_then(|v| v.as_i64());
                    let computer = value.find("computer").and_then(|v| v.as_bool()).unwrap_or(false);
                    let team = value.find("team").and_then(|v| v.as_i64()).unwrap_or(0).clamp(0, 255) as u8;
                    let wants = sub_race == "UED";
                    match slot {
                        // 로비에 새로 들어옴: 전부 초기화
                        Some(-1) => {
                            LOCAL_WANTS_UED.store(false, Ordering::Relaxed);
                            COMPUTER_UED.store(0, Ordering::Relaxed);
                        }
                        Some(id) if computer && (0..8).contains(&id) => {
                            let bit = 1u32 << id;
                            COMPUTER_UED_TEAM[id as usize].store(team, Ordering::Relaxed);
                            if wants {
                                COMPUTER_UED.fetch_or(bit, Ordering::Relaxed);
                            } else {
                                COMPUTER_UED.fetch_and(!bit, Ordering::Relaxed);
                            }
                        }
                        _ if !computer => LOCAL_WANTS_UED.store(wants, Ordering::Relaxed),
                        _ => log::warn!("RequestSubRace: bad computer slot {:?}", slot),
                    }
                    log::info!(
                        "RequestSubRace: slot={:?} computer={} team={} subRace={:?} -> local_ued={} computer_ued={:#x} (not passed to engine)",
                        slot, computer, team, sub_race,
                        LOCAL_WANTS_UED.load(Ordering::Relaxed),
                        COMPUTER_UED.load(Ordering::Relaxed),
                    );
                    // 엔진은 이 endpoint를 모르므로 넘기지 않는다.
                    return 0;
                }
                "RequestRaceChange" => {
                    log::debug!(
                        "RequestRaceChange: slot={:?} race={:?}",
                        value.find("id").and_then(|v| v.as_i64()),
                        value.find("race").and_then(|v| v.as_str()),
                    );
                }
                _ => (),
            }
        }
        Err(e) => {
            // 구조를 못 읽으면 예전 방식(문자열 탐색)으로 한 번 더 시도한다.
            let mut found = Scan::default();
            scan_memory(json as usize, 0, &mut found);
            log::warn!(
                "FAILED TO PARSE LOBBY MESSAGE: {} / fallback scan: sub_race={} ued={} / head={}",
                e,
                found.sub_race_endpoint,
                found.ued_value,
                hex_head(json as usize, 0x40),
            );
            if found.sub_race_endpoint {
                LOCAL_WANTS_UED.store(found.ued_value, Ordering::Relaxed);
                log::info!("RequestSubRace (fallback): wants_ued={}", found.ued_value);
                return 0;
            }
        }
    }
    orig(lobby, json)
}

#[derive(Default)]
struct Scan {
    sub_race_endpoint: bool,
    ued_value: bool,
    reads: u32,
}

const SCAN_BYTES: usize = 0x80;
const SCAN_DEPTH: u32 = 3;
const SCAN_MAX_READS: u32 = 256;

/// 포인터 크기와 "사용자 메모리처럼 보이는" 주소 범위
const PTR_SIZE: usize = mem::size_of::<usize>();
#[cfg(target_pointer_width = "64")]
const USER_MAX: usize = 0x0000_7fff_ffff_ffff;
// 32비트: LAA(Large Address Aware) 프로세스면 0x8000_0000 위도 쓰이므로 넓게 잡는다.
#[cfg(target_pointer_width = "32")]
const USER_MAX: usize = 0xffff_0000;

unsafe fn scan_memory(addr: usize, depth: u32, out: &mut Scan) {
    if depth > SCAN_DEPTH || out.reads >= SCAN_MAX_READS || !is_readable(addr, SCAN_BYTES) {
        return;
    }
    out.reads += 1;
    let bytes = std::slice::from_raw_parts(addr as *const u8, SCAN_BYTES);
    if contains(bytes, b"RequestSubRace") {
        out.sub_race_endpoint = true;
    }
    if contains(bytes, b"UED") {
        out.ued_value = true;
    }
    // 포인터 크기(64비트 8바이트, 32비트 4바이트)로 정렬된 값 중 포인터처럼 보이는 것을 따라간다.
    for chunk in bytes.chunks_exact(PTR_SIZE) {
        let p = usize::from_le_bytes(chunk.try_into().unwrap());
        // 64비트 RapidJSON은 포인터 위 16비트에 종류 표시를 섞어 둔다 → 떼어낸다.
        #[cfg(target_pointer_width = "64")]
        let p = p & 0x0000_ffff_ffff_ffff;
        if p > 0x10000 && p < USER_MAX && p & (PTR_SIZE - 1) == 0 && p != addr {
            scan_memory(p, depth + 1, out);
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

unsafe fn is_readable(addr: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_GUARD, PAGE_NOACCESS,
    };
    let mut start = addr;
    // 32비트에서 주소 끝부분이면 덧셈이 넘칠 수 있으므로 checked_add
    let Some(end) = addr.checked_add(len) else { return false };
    while start < end {
        let mut info: MEMORY_BASIC_INFORMATION = mem::zeroed();
        let size = mem::size_of::<MEMORY_BASIC_INFORMATION>();
        if VirtualQuery(start as *const c_void, &mut info, size) != size {
            return false;
        }
        if info.State != MEM_COMMIT || info.Protect & (PAGE_NOACCESS | PAGE_GUARD) != 0 || info.Protect == 0 {
            return false;
        }
        // 주소 공간 맨 끝까지 이어지는 영역이면 덧셈이 넘친다 = 끝까지 읽을 수 있음
        let Some(region_end) = (info.BaseAddress as usize).checked_add(info.RegionSize) else {
            return true;
        };
        if region_end <= start {
            return false;
        }
        start = region_end;
    }
    true
}

/// 메모리 앞부분을 16진수 문자열로 (읽을 수 없으면 "unreadable")
unsafe fn hex_head(addr: usize, len: usize) -> String {
    if !is_readable(addr, len) {
        return "unreadable".into();
    }
    std::slice::from_raw_parts(addr as *const u8, len)
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

// ---------------------------------------------------------------------------
// 2. 게임 시작: 내 UED 여부를 게임 명령으로 알린다
// ---------------------------------------------------------------------------
unsafe fn frame_count() -> Option<u32> {
    let game = load::<PtrGetter>(&GAME)?() as *mut Game;
    if game.is_null() {
        None
    } else {
        Some((*game).frame_count)
    }
}

unsafe extern "C" fn frame_hook() {
    let Some(frame) = frame_count() else { return };

    // 프레임이 줄었다 = 새 게임. 게임별 상태 초기화.
    if frame < LAST_FRAME.load(Ordering::Relaxed) || LAST_FRAME.load(Ordering::Relaxed) == u32::MAX {
        UED_PLAYERS.store(0, Ordering::Relaxed);
        SENT_THIS_GAME.store(false, Ordering::Relaxed);
        let msg = format!(
            "game start: frame={} wants_ued={} replay={}",
            frame,
            LOCAL_WANTS_UED.load(Ordering::Relaxed),
            load::<U32Getter>(&IS_REPLAY).map(|f| f() != 0).unwrap_or(false),
        );
        log::info!("{}", msg);
        chat(&msg);
        log_players();
        if let Some(path) = logger::path() {
            chat(&format!("log: {}", path.display()));
        }
    }
    LAST_FRAME.store(frame, Ordering::Relaxed);

    let replay = load::<U32Getter>(&IS_REPLAY).map(|f| f() != 0).unwrap_or(false);
    let local = LOCAL_WANTS_UED.load(Ordering::Relaxed);
    let computers = COMPUTER_UED.load(Ordering::Relaxed);
    if replay
        || (!local && computers == 0)
        || SENT_THIS_GAME.load(Ordering::Relaxed)
        || frame >= SEND_DEADLINE_FRAMES / 2
    {
        return;
    }
    if !SEND_UED_COMMAND {
        SENT_THIS_GAME.store(true, Ordering::Relaxed);
        log::info!("SEND_UED_COMMAND=false: UED command not sent (experiment)");
        chat("UED command disabled (experiment)");
        return;
    }
    if let Some(send) = load::<SendCommandFn>(&SEND_COMMAND) {
        // 나 자신 + 방장이 정한 컴퓨터 슬롯마다 명령 하나씩
        let mut targets = Vec::new();
        if local {
            targets.push(TARGET_SELF);
        }
        // 로비 번호 -> 게임 번호 변환.
        // 시작 자리가 랜덤이라 로비 슬롯 번호와 게임 플레이어 번호가 다르다.
        // 그래서 "UED로 고른 컴퓨터가 몇 명인지"만 세고,
        // 게임 안의 테란 컴퓨터 중 앞에서부터 그 수만큼 UED로 만든다.
        for player in computer_ued_players(computers) {
            targets.push(player);
        }
        for &target in &targets {
            let x = UED_PING_X.to_le_bytes();
            let cmd: [u8; PING_CMD_LEN as usize] = [PING_CMD, x[0], x[1], target, UED_PING_Y_HIGH];
            send(cmd.as_ptr() as *const c_void, PING_CMD_LEN);
            log::debug!("sent UED command (ping) at frame {} target={:#x}", frame, target);
        }
        chat(&format!("sent {} UED command(s)", targets.len()));
        SENT_THIS_GAME.store(true, Ordering::Relaxed);
        // 다음 로비에서 다시 고르게 한다 (이전 로비의 선택이 남지 않도록).
        LOCAL_WANTS_UED.store(false, Ordering::Relaxed);
        COMPUTER_UED.store(0, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// 3. 명령 처리: 모든 클라이언트에서 같은 프레임에 실행됨
// ---------------------------------------------------------------------------
unsafe extern "C" fn leave_game_hook(
    data: *const u8,
    len: u32,
    player: u32,
    unique_player: u32,
    orig: unsafe extern "C" fn(*const u8, u32),
) {
    log::debug!(
        "leave game command: player={} unique={} len={} frame={:?} wants_ued={} ued_players={:#x}",
        player, unique_player, len, frame_count(),
        LOCAL_WANTS_UED.load(Ordering::Relaxed),
        UED_PLAYERS.load(Ordering::Relaxed),
    );
    orig(data, len);
    log::debug!("leave game command: engine finished");
}

unsafe extern "C" fn ping_command_hook(
    data: *const u8,
    len: u32,
    player: u32,
    _unique_player: u32,
    orig: unsafe extern "C" fn(*const u8, u32),
) {
    // 표시가 없는 핑 = 진짜 미니맵 핑 → 엔진에 그대로 넘긴다.
    let is_ued = len >= PING_CMD_LEN && {
        let cmd = std::slice::from_raw_parts(data, PING_CMD_LEN as usize);
        i16::from_le_bytes([cmd[1], cmd[2]]) == UED_PING_X && cmd[4] == UED_PING_Y_HIGH
    };
    if !is_ued {
        orig(data, len);
        return;
    }
    // UED 알림 → 엔진의 핑 처리는 부르지 않는다.
    let cmd = std::slice::from_raw_parts(data, PING_CMD_LEN as usize);
    log::debug!("UED command received: player={} bytes={:02x?} frame={:?}", player, cmd, frame_count());
    chat(&format!("command received: player={}", player));
    if player >= 8 {
        log::warn!("command rejected: bad player");
        return;
    }
    // 대상: 보낸 사람 자신, 또는 컴퓨터 플레이어 (사람 플레이어를 남이 바꾸는 건 거부)
    let target = if cmd[3] == TARGET_SELF { player } else { cmd[3] as u32 };
    if target >= 8 {
        log::warn!("command rejected: bad target {}", target);
        return;
    }
    if target != player && !is_computer(target) {
        log::warn!("command rejected: player {} tried to change non-computer player {}", player, target);
        chat("command rejected: target is not a computer");
        return;
    }
    let player = target;
    if frame_count().map(|f| f >= SEND_DEADLINE_FRAMES).unwrap_or(true) {
        log::warn!("command rejected: too late, frame={:?}", frame_count());
        chat("command rejected: too late");
        return;
    }
    let bit = 1u32 << player;
    if UED_PLAYERS.fetch_or(bit, Ordering::Relaxed) & bit != 0 {
        return; // 이미 처리됨
    }
    spawn_ued_units(player);
    log::info!("player {} is now UED", player);
    print(b"\x07UED forces have arrived.\0");
}

/// 진단: 게임 시작 시 플레이어 표 전체를 로그에 남긴다 (로비 슬롯 번호와 비교용).
unsafe fn log_players() {
    let Some(players_fn) = load::<PtrGetter>(&PLAYERS) else {
        log::warn!("players table: not available");
        return;
    };
    let players = players_fn() as *const Player;
    let game = load::<PtrGetter>(&GAME).map(|f| f() as *const Game).unwrap_or(std::ptr::null());
    if players.is_null() {
        return;
    }
    for i in 0..8usize {
        let p = &*players.add(i);
        let name_len = p.name.iter().position(|&b| b == 0).unwrap_or(p.name.len());
        let name = String::from_utf8_lossy(&p.name[..name_len]);
        let (start_type, start_race) = if game.is_null() {
            (0, 0)
        } else {
            ((*game).starting_player_types[i], (*game).starting_races[i])
        };
        log::debug!(
            "player {}: id={} storm_id={} type={} race={} team={} name={:?} start_type={} start_race={}",
            i, p.id, p.storm_id as i32, p.player_type, p.race, p.team, name, start_type, start_race
        );
        // 진단: 플레이어 색깔이 게임 어디에 남는지 (로비 색과 비교용)
        if !game.is_null() {
            let g = &*game;
            log::debug!(
                "  color {}: minimap={} palette={:02x?} rgba={:02x?}",
                i, g.player_minimap_color[i], g.player_color_palette[i], g.scr_init_color_rgba[i]
            );
        }
    }
    if !game.is_null() {
        let g = &*game;
        log::debug!("color pref (16)={:?} color_unk={:?}", g.scr_player_color_preference, g.scr_color_unk);
    }
    log_rgb_colors();
}

/// samase 변수 하나 읽기. **samase_plugin_init 안에서만** 호출할 것.
/// 배열 변수는 배열 주소가 나온다.
unsafe fn read_var_init(api: *const PluginApi, var: VarId) -> Option<usize> {
    let api = &*api;
    let id = var as u16;
    let mut state = 0u8;
    (api.load_vars)(&id, &mut state, 1);
    if state < 2 {
        log::warn!("samase var {}: state={} (0=none, 1=old samase)", id, state);
        return None;
    }
    let mut out = 0usize;
    (api.read_vars)(&id, &mut out, 1);
    Some(out)
}

/// 진단: SC:R 실제 플레이어 색 (게임 번호 순서, [f32; 4] RGBA 배열)
unsafe fn log_rgb_colors() {
    let addr = RGB_COLORS.load(Ordering::Relaxed);
    log::debug!("rgb colors: array={:#x}", addr);
    if addr == 0 || !is_readable(addr, 12 * 16) {
        log::warn!("rgb colors: array not readable");
        return;
    }
    let arr = addr as *const [f32; 4];
    for i in 0..12usize {
        let c = *arr.add(i);
        let b = |f: f32| (f.clamp(0.0, 1.0) * 255.0).round() as u8;
        log::debug!(
            "  rgb {}: #{:02X}{:02X}{:02X} a={:.2} raw={:?}",
            i, b(c[0]), b(c[1]), b(c[2]), c[3], c
        );
    }
}

/// 게임 플레이어 번호(0~7)의 정보. 플레이어 표는 게임 번호 순서다.
unsafe fn player_info(player: u32) -> Option<(u8, u8, u8)> {
    let players_fn = load::<PtrGetter>(&PLAYERS)?;
    let players = players_fn() as *const Player;
    if players.is_null() || player >= 8 {
        return None;
    }
    let p = &*players.add(player as usize);
    Some((p.player_type, p.race, p.team))
}

/// 게임 플레이어가 컴퓨터인지 (플레이어 표 type: 1 = 컴퓨터, 2 = 사람)
unsafe fn is_computer(player: u32) -> bool {
    let info = player_info(player);
    log::debug!("player {} (type, race, team)={:?}", player, info);
    matches!(info, Some((1, _, _)))
}

/// SC:R 색 번호 -> RGB. 번호는 로비 색 선택 번호(aice 문서와 같음).
/// 값은 게임 로그(RgbColors)에서 직접 확인한 것. 11(Dark Aqua), 14(Cyan)는 로비에서 못 고름.
/// 22(기본/랜덤), 23(맵 지정)은 실제 색을 알 수 없으므로 None -> 팀/종족 예비 방식 사용.
const COLOR_RGB: [Option<[u8; 3]>; 24] = [
    Some([0xF4, 0x04, 0x04]), // 0 Red
    Some([0x0C, 0x48, 0xCC]), // 1 Blue
    Some([0x2C, 0xB4, 0x94]), // 2 Teal
    Some([0x88, 0x40, 0x9C]), // 3 Purple
    Some([0xF8, 0x8C, 0x14]), // 4 Orange
    Some([0x70, 0x30, 0x14]), // 5 Brown
    Some([0xCC, 0xE0, 0xD0]), // 6 White
    Some([0xFC, 0xFC, 0x38]), // 7 Yellow
    Some([0x08, 0x80, 0x08]), // 8 Green
    Some([0xFC, 0xFC, 0x7C]), // 9 Pale Yellow
    Some([0xEC, 0xC4, 0xB0]), // 10 Tan
    None,                     // 11 Dark Aqua (로비 선택 불가)
    Some([0x74, 0xA4, 0x7C]), // 12 Pale Green
    Some([0x72, 0x90, 0xB8]), // 13 Bluish Grey
    None,                     // 14 Cyan (로비 선택 불가)
    Some([0xFF, 0xC4, 0xE4]), // 15 Pink
    Some([0x80, 0x80, 0x00]), // 16 Olive
    Some([0xD2, 0xF5, 0x3C]), // 17 Lime
    Some([0x00, 0x00, 0x80]), // 18 Navy
    Some([0xF0, 0x32, 0xE6]), // 19 Magenta
    Some([0x80, 0x80, 0x80]), // 20 Grey
    Some([0x3C, 0x3C, 0x3C]), // 21 Black
    None,                     // 22 Default / Random
    None,                     // 23 Map specified
];

fn color_rgb(id: u8) -> Option<[u8; 3]> {
    COLOR_RGB.get(id as usize).copied().flatten()
}

/// 게임 플레이어의 실제 색 (RgbColors 배열, 게임 번호 순서)
unsafe fn player_rgb(player: u32) -> Option<[u8; 3]> {
    let addr = RGB_COLORS.load(Ordering::Relaxed);
    if addr == 0 || player >= 8 || !is_readable(addr, 8 * 16) {
        return None;
    }
    let c = *(addr as *const [f32; 4]).add(player as usize);
    if c[3] <= 0.0 {
        return None;
    }
    let b = |f: f32| (f.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some([b(c[0]), b(c[1]), b(c[2])])
}

/// 로비 슬롯 비트(COMPUTER_UED) -> UED로 만들 게임 플레이어 번호 목록.
/// 주의: Game.starting_player_types / starting_races 는 *로비 슬롯 순서*,
///       Player 표는 *게임 번호 순서*다 (로그로 확인).
unsafe fn computer_ued_players(slots: u32) -> Vec<u8> {
    let Some(game_fn) = load::<PtrGetter>(&GAME) else { return Vec::new() };
    let game = game_fn() as *const Game;
    if game.is_null() || slots == 0 {
        return Vec::new();
    }
    // 1) 로비 쪽: UED로 고른 슬롯 중 진짜 "테란 컴퓨터" 슬롯만, 팀 번호와 함께
    let mut wanted: Vec<(usize, u8)> = Vec::new();
    for slot in 0..8usize {
        if slots & (1 << slot) == 0 {
            continue;
        }
        let kind = (*game).starting_player_types[slot];
        let race = (*game).starting_races[slot];
        let team = COMPUTER_UED_TEAM[slot].load(Ordering::Relaxed);
        let ok = (kind == 1 || kind == 5) && race == 1;
        log::debug!("lobby slot {} wants UED: start_type={} start_race={} team={} -> {}",
            slot, kind, race, team, if ok { "ok" } else { "ignored (not a Terran computer)" });
        if ok {
            wanted.push((slot, team));
        }
    }
    // 2) 게임 쪽: 테란 컴퓨터 후보 (번호 순)
    let candidates: Vec<(u32, u8)> = (0..8u32)
        .filter_map(|p| match player_info(p) {
            Some((1, 1, team)) => Some((p, team)),
            _ => None,
        })
        .collect();
    log::debug!("Terran computers in game (player, team): {:?}", candidates);

    // 3) 색으로 로비 슬롯 <-> 게임 플레이어를 짝짓는다 (색은 겹치지 않으므로 정확함)
    //    로비 슬롯의 색 번호(scr_player_color_preference, 슬롯 순서)
    //    -> RGB (COLOR_RGB 표) -> 같은 RGB를 가진 게임 플레이어 (RgbColors, 게임 번호 순서)
    let mut slot_of_player: [Option<usize>; 8] = [None; 8];
    for slot in 0..8usize {
        let color_id = (*game).scr_player_color_preference[slot];
        let Some(rgb) = color_rgb(color_id) else { continue };
        let matches: Vec<u32> = (0..8u32).filter(|&p| player_rgb(p) == Some(rgb)).collect();
        if let [p] = matches[..] {
            slot_of_player[p as usize] = Some(slot);
        }
    }
    log::debug!("color match (game player -> lobby slot): {:?}", slot_of_player);

    let mut out: Vec<u8> = Vec::new();
    let mut by_fallback: Vec<(usize, u8)> = Vec::new();
    for &(slot, team) in &wanted {
        let by_color = (0..8u32).find(|&p| slot_of_player[p as usize] == Some(slot));
        match by_color {
            Some(p) if candidates.iter().any(|&(c, _)| c == p) => {
                log::info!("lobby slot {} -> game player {} (by color {})",
                    slot, p, (*game).scr_player_color_preference[slot]);
                out.push(p as u8);
            }
            Some(p) => {
                log::warn!("lobby slot {}: color points to player {} but it is not a Terran computer", slot, p);
                by_fallback.push((slot, team));
            }
            None => {
                log::info!("lobby slot {}: no color match (color id {}) -> team/race fallback",
                    slot, (*game).scr_player_color_preference[slot]);
                by_fallback.push((slot, team));
            }
        }
    }

    // 4) 예비: 색으로 못 찾은 슬롯은 예전처럼 팀 + 종족으로.
    //    단, 색으로 "다른 슬롯"이라고 확인된 플레이어는 후보에서 뺀다.
    let free = |p: u32, out: &Vec<u8>| {
        !out.contains(&(p as u8))
            && match slot_of_player[p as usize] {
                Some(s) => slots & (1 << s) != 0,
                None => true,
            }
    };
    // 팀이 정해진 슬롯부터 처리해야, 팀 없는 슬롯이 남의 팀 컴퓨터를 먼저 가져가지 않는다.
    by_fallback.sort_by_key(|&(_, team)| team == 0);
    for &(slot, team) in &by_fallback {
        let pick = candidates.iter()
            .find(|&&(p, t)| team != 0 && t == team && free(p, &out))
            .or_else(|| {
                if team != 0 {
                    log::warn!("slot {}: no Terran computer on team {} -> falling back to any", slot, team);
                }
                candidates.iter().find(|&&(p, _)| free(p, &out))
            });
        match pick {
            Some(&(p, t)) => {
                log::info!("lobby slot {} (team {}) -> game player {} (team {}) (fallback)", slot, team, p, t);
                out.push(p as u8);
            }
            None => log::warn!("lobby slot {}: no Terran computer left in game", slot),
        }
    }
    let wanted = wanted.len();
    log::info!("computer UED: {} wanted -> game players {:?}", wanted, out);
    out
}

/// 엔진의 유닛 생성을 엿봐서 플레이어별 skin 값을 기억한다. 생성 자체는 그대로 진행.
unsafe extern "C" fn create_unit_hook(
    unit_id: u32,
    x: i32,
    y: i32,
    player: u32,
    skin: *const u8,
    orig: CreateUnitFn,
) -> *mut c_void {
    // 시작 유닛을 만들 때 쓰는 형식만 복사한다: [플레이어, 플레이어, ff x6, ...]
    // (이 형식은 다른 메모리를 가리키는 포인터가 없어 복사본만으로 완전하다)
    if (player as usize) < 12 && !skin.is_null() && is_readable(skin as usize, SKIN_COPY_SIZE) {
        let src = std::slice::from_raw_parts(skin, SKIN_COPY_SIZE);
        let start_format = src[0] as u32 == player
            && src[1] as u32 == player
            && src[2..8].iter().all(|&b| b == 0xff);
        let bit = 1u32 << player;
        if start_format && SKIN_VALID.load(Ordering::Relaxed) & bit == 0 {
            (*SKIN_COPY.0.get())[player as usize].copy_from_slice(src);
            SKIN_VALID.fetch_or(bit, Ordering::Relaxed);
            log::debug!(
                "skin copied for player {} from engine create_unit id={:#x}: {}",
                player, unit_id, hex_head(skin as usize, 16)
            );
        } else if player < 8 {
            log::debug!(
                "engine create_unit: id={:#x} at ({}, {}) player={} skin_head={}",
                unit_id, x, y, player, hex_head(skin as usize, 16)
            );
        }
    }
    orig(unit_id, x, y, player, skin)
}

/// player의 unit_id 유닛 중 첫 번째의 위치
unsafe fn find_own_unit_position(player: u8, unit_id: u16) -> Option<(i32, i32)> {
    let first = load::<PtrGetter>(&FIRST_ACTIVE_UNIT)?;
    let mut unit = first() as *mut Unit;
    let mut guard = 0;
    while !unit.is_null() && guard < 5000 {
        guard += 1;
        if (*unit).player == player && (*unit).unit_id == unit_id {
            let pos = (*unit).flingy.position;
            return Some((pos.x as i32, pos.y as i32));
        }
        unit = (*unit).flingy.next as *mut Unit;
    }
    None
}

/// UED 플레이어의 시작 위치에 UED_SPAWNS 유닛을 만든다.
/// 게임 명령 처리 중(모든 PC에서 같은 프레임)에 불리므로 동기화가 유지된다.
unsafe fn spawn_ued_units(player: u32) {
    let Some(create) = load::<CreateUnitFn>(&CREATE_UNIT) else { return };
    let Some(finish_pre) = load::<FinishUnitFn>(&FINISH_UNIT_PRE) else { return };
    let Some(finish_post) = load::<FinishUnitFn>(&FINISH_UNIT_POST) else { return };
    let Some(game_fn) = load::<PtrGetter>(&GAME) else { return };
    let game = game_fn() as *mut Game;
    if game.is_null() || player >= 8 {
        log::warn!("spawn skipped: game={:p} player={}", game, player);
        return;
    }
    // 기준점: 그 플레이어의 본진 위치 (랜덤 시작 위치여도 정확). 없으면 맵 시작 위치.
    let [sx0, sy0] = (*game).start_position[player as usize];
    let start = (sx0 as i32, sy0 as i32);
    let base = find_own_unit_position(player as u8, BASE_UNIT_ID);
    let (x, y) = base.unwrap_or(start);
    log::debug!(
        "spawn for player {}: base={:?} start_position={:?} -> using ({}, {})",
        player, base, start, x, y
    );
    chat(&format!("spawn for player {} at ({}, {})", player, x, y));

    // skin은 엔진이 이 플레이어의 시작 유닛을 만들 때 넘긴 값을 빌린다. 없으면 만들지 않는다
    // (빈 값을 넘기면 리마스터 엔진이 바로 꺼진다).
    let skin = if SKIN_VALID.load(Ordering::Relaxed) & (1 << player) != 0 {
        (*SKIN_COPY.0.get())[player as usize].as_ptr()
    } else {
        std::ptr::null()
    };
    if skin.is_null() {
        log::warn!("spawn skipped: no skin value seen for player {} yet", player);
        chat("spawn skipped: no skin value");
        return;
    }
    log::debug!("using copied skin for player {}: {}", player, hex_head(skin as usize, 16));

    let mut made = 0;
    for spawn in UED_SPAWNS {
        let (sx, sy) = (x + spawn.dx, y + spawn.dy);
        // 게임이 튕겨도 어디서 멈췄는지 남도록 부르기 직전에 기록
        log::debug!("create_unit(id={:#x}, x={}, y={}, player={})", spawn.unit_id, sx, sy, player);
        let unit = create(spawn.unit_id as u32, sx, sy, player, skin);
        if unit.is_null() {
            log::warn!("create_unit failed: id={:#x} at ({}, {})", spawn.unit_id, sx, sy);
            continue;
        }
        finish_pre(unit);
        finish_post(unit);
        made += 1;
        log::debug!("  created {:p}", unit);
    }
    log::info!("spawned {}/{} units for player {}", made, UED_SPAWNS.len(), player);
    chat(&format!("spawned {}/{} units", made, UED_SPAWNS.len()));
}
