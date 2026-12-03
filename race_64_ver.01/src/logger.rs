//! 파일 로거: `log` 크레이트의 `log::error!` / `warn!` / `info!` / `debug!` / `trace!`를 파일에 기록한다.
//!
//! 로그 파일 위치 (앞에서부터 쓸 수 있는 곳을 고른다)
//! 1. 환경 변수 UED_LOG_DIR로 지정한 폴더 (직접 정하고 싶을 때)
//! 2. 모드를 실행한 폴더 (프로세스의 작업 폴더)
//! 3. 플러그인 DLL이 있는 폴더
//! 4. 사용자 임시 폴더 (Win+R → %TEMP%) — 위가 모두 쓰기 불가일 때만 쓰는 비상용
//! 앞 순서의 폴더에 쓰지 못했으면, 그 이유를 로그 맨 앞에 남긴다.
//!
//! 기록 수준
//! - 디버그 빌드: debug 이상 전부
//! - 릴리스 빌드: info 이상
//! - 환경 변수 UED_LOG=trace/debug/info/warn/error/off 로 덮어쓸 수 있다.
//!
//! 플러그인이 패닉하면(panic=abort라 바로 종료됨) 종료 직전에 패닉 내용과 위치를 남긴다.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use log::{LevelFilter, Log, Metadata, Record};

const LOG_NAME: &str = "ued_race.log";

struct FileLogger {
    file: Mutex<File>,
    start: Instant,
    level: LevelFilter,
}

static LOGGER: OnceLock<FileLogger> = OnceLock::new();
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let t = self.start.elapsed();
        if let Ok(mut f) = self.file.lock() {
            let _ = writeln!(
                f,
                "[{:>6}.{:03}] {:<5} {}",
                t.as_secs(),
                t.subsec_millis(),
                record.level(),
                record.args()
            );
            // 게임이 튕겨도 직전 줄까지 남도록 매번 비운다.
            let _ = f.flush();
        }
    }

    fn flush(&self) {
        if let Ok(mut f) = self.file.lock() {
            let _ = f.flush();
        }
    }
}

/// 로거를 켠다. 성공하면 로그 파일 경로를 돌려준다. 여러 번 불러도 한 번만 초기화된다.
pub fn init() -> Option<&'static PathBuf> {
    if let Some(path) = LOG_PATH.get() {
        return Some(path);
    }
    let level = level_from_env().unwrap_or(if cfg!(debug_assertions) {
        LevelFilter::Debug
    } else {
        LevelFilter::Info
    });
    if level == LevelFilter::Off {
        return None;
    }

    let mut failures = Vec::new();
    for (label, path) in candidate_paths() {
        let mut file = match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => f,
            Err(e) => {
                failures.push(format!("{} {}: {}", label, path.display(), e));
                continue;
            }
        };
        let _ = writeln!(file, "\n===== ued_race session start =====");
        let logger = FileLogger { file: Mutex::new(file), start: Instant::now(), level };
        if LOGGER.set(logger).is_err() {
            return LOG_PATH.get();
        }
        let logger = LOGGER.get().unwrap();
        if log::set_logger(logger).is_err() {
            return None;
        }
        log::set_max_level(level);
        let _ = LOG_PATH.set(path);
        install_panic_hook();
        let path = LOG_PATH.get().unwrap();
        for f in &failures {
            log::warn!("could not write log to {}", f);
        }
        log::info!("log file: {}", path.display());
        log::info!("log level: {}", level);
        return Some(path);
    }
    None
}

/// 지금 쓰고 있는 로그 파일 경로
pub fn path() -> Option<&'static PathBuf> {
    LOG_PATH.get()
}

fn level_from_env() -> Option<LevelFilter> {
    let value = std::env::var("UED_LOG").ok()?;
    value.trim().parse().ok()
}

fn candidate_paths() -> Vec<(&'static str, PathBuf)> {
    let mut out = Vec::new();
    if let Some(dir) = std::env::var_os("UED_LOG_DIR") {
        out.push(("UED_LOG_DIR", PathBuf::from(dir).join(LOG_NAME)));
    }
    if let Ok(dir) = std::env::current_dir() {
        out.push(("launch folder", dir.join(LOG_NAME)));
    }
    if let Some(dir) = dll_dir() {
        out.push(("plugin folder", dir.join(LOG_NAME)));
    }
    out.push(("temp folder", std::env::temp_dir().join(LOG_NAME)));
    out
}

/// 이 플러그인 DLL이 있는 폴더
#[cfg(windows)]
fn dll_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
        GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    };
    unsafe {
        let mut module = std::ptr::null_mut();
        // 이 함수의 주소가 들어 있는 모듈 = 이 DLL
        let ok = GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            dll_dir as *const () as *const u16,
            &mut module,
        );
        if ok == 0 {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let len = GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) as usize;
        if len == 0 || len >= buf.len() {
            return None;
        }
        let path = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
        path.parent().map(|p| p.to_path_buf())
    }
}

#[cfg(not(windows))]
fn dll_dir() -> Option<PathBuf> {
    None
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "?".into());
        let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "(no message)".into()
        };
        log::error!("PANIC at {}: {}", location, message);
    }));
}
