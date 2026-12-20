use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::theme::ThemeMode;

/// Which shell the single window is wearing.
///
/// `Mini` is the default: the point of the app is to keep device status in the
/// corner of the eye, and the workbench is one click away from the widget. A
/// first launch that opens a full window over whatever the user was doing gets
/// in the way.
///
/// 这是**运行时状态，不写进 config.json**：启动固定从浮窗开始（见
/// `Panel::new`），切换发生在运行期，落盘只会把"上次退出时在哪"存下来，
/// 而那正是启动逻辑刻意不沿用的东西。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunMode {
    Desktop,
    #[default]
    Mini,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub theme: ThemeMode,
    /// 当前处于哪种壳。`skip`：这是运行时状态，启动逻辑固定从浮窗开始，
    /// 存进 config.json 只会产生一个永远被覆盖的死值。
    #[serde(skip)]
    pub mode: RunMode,
    /// Outer top-left of the mini widget, **in physical pixels**.
    ///
    /// 物理像素而不是逻辑坐标：逻辑坐标的含义取决于保存时那块屏幕的缩放，
    /// 换到另一块不同缩放的显示器后再按当前缩放还原就会整体偏移。
    pub mini_pos: Option<[f32; 2]>,
    /// Keep the widget above other windows.
    pub mini_pinned: bool,
    /// Last geometry of the main window, so leaving the widget restores what
    /// the user actually had instead of a hard-coded default.
    ///
    /// `main_pos` 是物理像素；`main_size` 仍是逻辑点——尺寸跟随界面缩放，
    /// 位置是桌面上的绝对坐标，两者的量纲本来就不同。
    pub main_pos: Option<[f32; 2]>,
    pub main_size: Option<[f32; 2]>,
    /// `main_pos` / `mini_pos` 是否已经是物理像素。旧版本存的是逻辑坐标，
    /// 读到 false 时按当前缩放换算一次并置 true（见 `Panel::new`）。
    pub pos_is_physical: bool,
    /// 每台鼠标首次读取到的各档 DPI，作为“恢复初始值”的基线。
    /// 键是设备 id + 型号 + 实例编号：同一接收器换鼠标后型号或编号会变，
    /// 不能共用旧值（见 `app::dpi_baseline_key`）。
    pub dpi_baseline: BTreeMap<String, Vec<u16>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: ThemeMode::default(),
            mode: RunMode::default(),
            mini_pos: None,
            mini_pinned: true,
            main_pos: None,
            main_size: None,
            // 老配置（和全新配置）都从这个值开始：全零位置本来就是 None，
            // 转换只是把“旧文件里的逻辑坐标”换成物理像素，然后置 true。
            pos_is_physical: false,
            dpi_baseline: BTreeMap::new(),
        }
    }
}

/// 读取失败又备份不了时置位：本次会话不允许写回，否则会把用户原始配置
/// 用默认值覆盖掉。文件被安全软件短暂占用是最常见的触发场景。
static WRITE_BLOCKED: AtomicBool = AtomicBool::new(false);

fn path() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .map(|base| PathBuf::from(base).join("PeriphHub").join("config.json"))
}

/// 尽力把原文件挪到 `.bak`。返回 true 表示原文件已经安全落盘。
///
/// 先把原文件改名成临时备份，成功后再替换旧 `.bak`：原文件被锁、改名
/// 失败时，上一份恢复副本必须原样保留，不能被“先删旧再改新”顺手清掉。
fn backup(path: &std::path::Path) -> bool {
    let bak = path.with_extension("json.bak");
    let staged = path.with_extension("json.bak.tmp");
    // 临时名可能是上一次替换中断留下的唯一副本（.bak 不在时不能删）。
    if bak.exists() {
        let _ = std::fs::remove_file(&staged);
    }
    if std::fs::rename(path, &staged).is_err() {
        return false;
    }
    // 新备份已经生成。旧副本删不掉也不影响安全，临时文件同样能恢复。
    if std::fs::remove_file(&bak).is_err() && bak.exists() {
        return true;
    }
    // 最后一次改名失败时原文件只在 staged 里；不能谎报备份成功让后续
    // save() 覆盖掉原始文件。
    std::fs::rename(&staged, &bak).is_ok()
}

pub fn load() -> Config {
    let Some(path) = path() else {
        return Config::default();
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        // 文件不存在是首次启动，按默认值处理且允许后续写入。
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            WRITE_BLOCKED.store(false, Ordering::Relaxed);
            return Config::default();
        }
        Err(e) => {
            crate::log::line("ERROR", &format!("config read error: {e}"));
            if !backup(&path) {
                WRITE_BLOCKED.store(true, Ordering::Relaxed);
            }
            return Config::default();
        }
    };
    match serde_json::from_str(&text) {
        Ok(c) => {
            WRITE_BLOCKED.store(false, Ordering::Relaxed);
            c
        }
        Err(e) => {
            crate::log::line("ERROR", &format!("config parse error: {e}"));
            // 先备份损坏文件再回退默认值，否则下次 save 会把用户原始配置
            // 直接覆盖掉，连排查现场都没有。
            if !backup(&path) {
                WRITE_BLOCKED.store(true, Ordering::Relaxed);
            }
            Config::default()
        }
    }
}

pub fn save(cfg: &Config) -> Result<(), String> {
    if WRITE_BLOCKED.load(Ordering::Relaxed) {
        return Err("配置文件读取失败且无法备份，已停止写入以保护原文件".into());
    }
    let path = path().ok_or_else(|| "无法定位 APPDATA 目录".to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建配置目录失败：{e}"))?;
    }
    let text = serde_json::to_string_pretty(cfg).map_err(|e| format!("序列化配置失败：{e}"))?;
    // 直接写目标文件意味着"截断成功、写入失败"会留下半个 JSON；而 load() 遇到
    // 损坏文件会重置为默认值，用户所有设置就没了。先写临时文件再原子替换。
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("写入配置失败：{e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("保存配置失败：{e}"))
}

#[cfg(test)]
mod tests {
    use super::backup;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "periphhub-config-test-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct LockedFile(HANDLE);

    impl Drop for LockedFile {
        fn drop(&mut self) {
            // SAFETY: `LockedFile` 只由 `lock_for_backup` 用有效句柄构造，
            // 且从不复制（无 Clone），析构时关闭一次。
            unsafe { CloseHandle(self.0) };
        }
    }

    /// 以不允许删除共享的方式打开：模拟被其它程序锁定的配置。
    fn lock_for_backup(path: &Path) -> LockedFile {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` 是带 NUL 结尾的宽路径且在调用期间存活；不传安全属性、
        // 模板或覆盖句柄，返回的句柄由 `LockedFile` 负责关闭。
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(handle, INVALID_HANDLE_VALUE, "打开测试文件失败");
        LockedFile(handle)
    }

    /// 原文件被锁定、改名失败时，已有的 `.bak` 必须原样保留。
    #[test]
    fn failed_backup_keeps_the_previous_copy() {
        let dir = temp_dir();
        let path = dir.join("config.json");
        let bak = path.with_extension("json.bak");
        std::fs::write(&path, b"broken").unwrap();
        std::fs::write(&bak, b"old-backup").unwrap();

        let locked = lock_for_backup(&path);
        assert!(!backup(&path), "原文件被锁定时备份必须失败");
        assert_eq!(
            std::fs::read(&bak).unwrap(),
            b"old-backup",
            "旧恢复副本不能被提前删除"
        );
        assert!(path.exists(), "原文件应留在原位");

        drop(locked);
        assert!(backup(&path), "解除锁定后应能备份");
        assert_eq!(std::fs::read(&bak).unwrap(), b"broken");
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 正常替换：新备份生成后旧副本才被换掉。
    #[test]
    fn backup_replaces_the_old_copy() {
        let dir = temp_dir();
        let path = dir.join("config.json");
        let bak = path.with_extension("json.bak");
        std::fs::write(&path, b"new-broken").unwrap();
        std::fs::write(&bak, b"old-backup").unwrap();

        assert!(backup(&path));
        assert_eq!(std::fs::read(&bak).unwrap(), b"new-broken");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
