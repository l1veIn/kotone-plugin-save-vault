//! 按需 Windows `ReadDirectoryChangesW` 写入边缘监听管理器：
//! 仅当已绑定游戏关联进程处于运行状态时挂载目录监听，游戏退出即通过 `SetEvent` + `CancelIoEx` 立刻卸载，零空转开销。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, Mutex};

/// 单个正在运行中的目录监听句柄。
struct ActiveWatcher {
    save_path: String,
    #[cfg(windows)]
    stop_signal: Arc<WinStopSignal>,
    debounce_task: tokio::task::JoinHandle<()>,
    blocking_task: tokio::task::JoinHandle<()>,
}

impl ActiveWatcher {
    fn stop(self) {
        #[cfg(windows)]
        self.stop_signal.signal();
        self.debounce_task.abort();
        // blocking_task 会在 stop_signal 触发后自动退出并关闭目录句柄
        drop(self.blocking_task);
    }
}

/// 回调签名：防抖期满后由管理器调用创建自动快照。
pub type AutoSaveCallback = Arc<dyn Fn(String) + Send + Sync>;

/// 管理所有游戏按需目录监听器的生命周期。
pub struct WatcherManager {
    active: Mutex<HashMap<String, ActiveWatcher>>,
    restoring: Mutex<HashSet<String>>,
    callback: AutoSaveCallback,
}

impl WatcherManager {
    pub fn new(callback: AutoSaveCallback) -> Self {
        Self {
            active: Mutex::new(HashMap::new()),
            restoring: Mutex::new(HashSet::new()),
            callback,
        }
    }

    /// 标记某游戏正在执行回滚（期间忽略目录变化事件，防止回滚写入误触发自动备份）。
    pub async fn set_restoring(&self, game_id: &str, active: bool) {
        let mut guard = self.restoring.lock().await;
        if active {
            guard.insert(game_id.to_string());
        } else {
            guard.remove(game_id);
        }
    }

    pub async fn is_restoring(&self, game_id: &str) -> bool {
        self.restoring.lock().await.contains(game_id)
    }

    /// 返回当前正在监听的 `gameId` 集合。
    pub async fn active_game_ids(&self) -> HashSet<String> {
        self.active.lock().await.keys().cloned().collect()
    }

    /// 根据当前期望监听列表 `{ gameId -> savePath }` 同步增删监听器。
    pub async fn reconcile(&self, desired: HashMap<String, String>, debounce_seconds: u64) {
        let mut active = self.active.lock().await;

        // 停止不再需要或路径变更的监听器
        let to_remove: Vec<String> = active
            .iter()
            .filter_map(|(id, w)| match desired.get(id) {
                Some(path) if path == &w.save_path => None,
                _ => Some(id.clone()),
            })
            .collect();

        for id in to_remove {
            if let Some(w) = active.remove(&id) {
                w.stop();
            }
        }

        // 启动新增的监听器
        for (game_id, save_path) in desired {
            if active.contains_key(&game_id) {
                continue;
            }
            let dir = PathBuf::from(&save_path);
            if !dir.is_dir() {
                continue;
            }
            if let Some(watcher) = spawn_dir_watcher(
                game_id.clone(),
                save_path,
                Duration::from_secs(debounce_seconds.clamp(1, 60)),
                self.callback.clone(),
            ) {
                active.insert(game_id, watcher);
            }
        }
    }

    /// 停止所有活跃监听器（插件关闭时调用）。
    pub async fn shutdown_all(&self) {
        let mut active = self.active.lock().await;
        for (_, w) in active.drain() {
            w.stop();
        }
    }
}

#[cfg(windows)]
struct WinStopSignal {
    event: isize,
}

#[cfg(windows)]
impl WinStopSignal {
    fn new() -> Option<Self> {
        use windows::Win32::System::Threading::CreateEventW;
        let handle = unsafe { CreateEventW(None, true, false, None) }.ok()?;
        Some(Self {
            event: handle.0 as isize,
        })
    }

    fn raw_handle(&self) -> windows::Win32::Foundation::HANDLE {
        windows::Win32::Foundation::HANDLE(self.event as *mut core::ffi::c_void)
    }

    fn signal(&self) {
        use windows::Win32::System::Threading::SetEvent;
        unsafe {
            let _ = SetEvent(self.raw_handle());
        }
    }
}

#[cfg(windows)]
impl Drop for WinStopSignal {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        unsafe {
            let _ = CloseHandle(self.raw_handle());
        }
    }
}

#[cfg(windows)]
fn spawn_dir_watcher(
    game_id: String,
    save_path: String,
    debounce: Duration,
    callback: AutoSaveCallback,
) -> Option<ActiveWatcher> {
    let stop_signal = Arc::new(WinStopSignal::new()?);
    let stop_c = stop_signal.clone();
    let dir_path = PathBuf::from(&save_path);
    let (tx, mut rx) = mpsc::unbounded_channel::<()>();

    let game_id_deb = game_id.clone();
    let debounce_task = tokio::spawn(async move {
        while rx.recv().await.is_some() {
            loop {
                tokio::select! {
                    biased;
                    msg = rx.recv() => {
                        if msg.is_none() {
                            return;
                        }
                    }
                    () = tokio::time::sleep(debounce) => {
                        break;
                    }
                }
            }
            callback(game_id_deb.clone());
        }
    });

    let blocking_task = tokio::task::spawn_blocking(move || {
        run_windows_rdcw_loop(dir_path, stop_c, tx);
    });

    Some(ActiveWatcher {
        save_path,
        stop_signal,
        debounce_task,
        blocking_task,
    })
}

#[cfg(windows)]
fn run_windows_rdcw_loop(
    dir_path: PathBuf,
    stop_signal: Arc<WinStopSignal>,
    notify_tx: mpsc::UnboundedSender<()>,
) {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_ACTION, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, ResetEvent, WaitForMultipleObjects, INFINITE,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    let wide: Vec<u16> = dir_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let dir_handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )
    };
    let Ok(dir_handle) = dir_handle else {
        return;
    };

    let Ok(io_event) = (unsafe { CreateEventW(None, true, false, None) }) else {
        unsafe {
            let _ = CloseHandle(dir_handle);
        }
        return;
    };

    let mut buffer = vec![0u8; 32 * 1024];
    let notify_filter =
        FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_SIZE;

    loop {
        unsafe {
            let _ = ResetEvent(io_event);
        }
        let mut overlapped = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };
        let mut bytes_returned: u32 = 0;

        let ok = unsafe {
            ReadDirectoryChangesW(
                dir_handle,
                buffer.as_mut_ptr() as *mut core::ffi::c_void,
                buffer.len() as u32,
                true,
                notify_filter,
                Some(&mut bytes_returned),
                Some(&mut overlapped),
                None,
            )
        };
        if ok.is_err() {
            break;
        }

        let handles = [io_event, stop_signal.raw_handle()];
        let wait_res = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if wait_res == WAIT_OBJECT_0 {
            let mut transferred: u32 = 0;
            let got =
                unsafe { GetOverlappedResult(dir_handle, &overlapped, &mut transferred, false) };
            if got.is_err() {
                break;
            }
            if transferred > 0 && has_relevant_change(&buffer[..transferred as usize]) {
                let _ = notify_tx.send(());
            }
        } else {
            // stop_signal 或失败：取消挂起 IO 并退出
            unsafe {
                let _ = CancelIoEx(dir_handle, Some(&overlapped));
                let mut ignored = 0u32;
                let _ = GetOverlappedResult(dir_handle, &overlapped, &mut ignored, true);
            }
            break;
        }
    }

    unsafe {
        let _ = CloseHandle(io_event);
        let _ = CloseHandle(dir_handle);
    }

    fn has_relevant_change(buf: &[u8]) -> bool {
        let mut offset = 0usize;
        while offset + std::mem::size_of::<FILE_NOTIFY_INFORMATION>() <= buf.len() {
            let info = unsafe { &*(buf.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION) };
            let name_bytes = info.FileNameLength as usize;
            let name_ptr = unsafe { buf.as_ptr().add(offset + 12) as *const u16 };
            let name_len = name_bytes / 2;
            let slice = if offset + 12 + name_bytes <= buf.len() {
                unsafe { std::slice::from_raw_parts(name_ptr, name_len) }
            } else {
                &[]
            };
            let fname = String::from_utf16_lossy(slice).to_ascii_lowercase();
            let _action: FILE_ACTION = info.Action;
            if !fname.ends_with(".tmp") && !fname.ends_with(".part") {
                return true;
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
        }
        false
    }
}

#[cfg(not(windows))]
fn spawn_dir_watcher(
    _game_id: String,
    _save_path: String,
    _debounce: Duration,
    _callback: AutoSaveCallback,
) -> Option<ActiveWatcher> {
    None
}
