use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, vec2, Align, Color32, CornerRadius, Layout, Margin, RichText, Stroke, Ui, UiBuilder,
    Vec2, ViewportCommand, WindowLevel,
};

use crate::autostart;
use crate::config::{self, Config, RunMode};
use crate::devices::{DeviceId, DeviceInfo, DeviceManager, Link, ReadMode};
use crate::diagnose;
use crate::theme::{self, ThemeMode};
use crate::tray::{self, Tray, TrayAction};
use crate::ui::mini;
use crate::ui::widgets::{
    activated, card, chip, divider, focus_ring, section_heading, split_row, toggle_row,
};
use crate::ui::{chrome, config_page, home};

/// 配置页浮层提示的停留与淡出时长。展示节奏由这里管理，而不是跟随
/// last_error 的出现/清空——设备侧一条成功消息就会把它清空，直接跟随
/// 会让提示闪烁，也回不到"读得完"的体验。
const ERR_TOAST_HOLD: Duration = Duration::from_secs(5);
const ERR_TOAST_FADE: Duration = Duration::from_secs(1);

/// 设置页诊断导出提示的展示时长。成功路径只是一条"文件写在哪"，没有
/// 需要用户处理的状态，留在页面上反而会过期成误导信息。
const DIAG_NOTICE_TTL: Duration = Duration::from_secs(8);

/// 配置页浮层提示的状态：展示哪条设备错误、从何时开始计时、是否已经走完
/// 整个展示周期。
struct ErrToast {
    msg: String,
    at: Instant,
    /// 这一次展示已经跑完。`last_error` 会一直留到下一条成功消息，如果同一条
    /// 错误每帧都重新起算，提示就永远停在满不透明度上——过期判断永远不成立。
    /// 所以同一条错误只展示一轮：换一条错误、或用户重新操作时才重新开始。
    done: bool,
}

/// 错误浮层在 `elapsed` 时刻的不透明度：保持期全不透明，淡出期线性降到 0；
/// 整个展示周期走完后返回 `None`，调用方据此把这一轮标成结束。
fn toast_alpha(elapsed: Duration) -> Option<f32> {
    if elapsed >= ERR_TOAST_HOLD + ERR_TOAST_FADE {
        return None;
    }
    if elapsed < ERR_TOAST_HOLD {
        return Some(1.0);
    }
    Some(1.0 - (elapsed - ERR_TOAST_HOLD).as_secs_f32() / ERR_TOAST_FADE.as_secs_f32())
}

/// 同一条错误还在 `last_error` 里挂着时沿用原来的计时；只有换了错误内容
/// （或之前没有提示）才重新起一轮，避免每帧刷新起点、淡出永远走不完。
fn toast_needs_restart(current: Option<&str>, err: &str) -> bool {
    current != Some(err)
}

const MAIN_SIZE: Vec2 = Vec2::new(1024.0, 720.0);
const MAIN_MIN: Vec2 = Vec2::new(600.0, 520.0);
/// Stands in for "no upper bound": winit rejects infinity here.
const MAIN_MAX: f32 = 16384.0;

/// Gap between the widget and the screen edge when it first appears.
const MINI_MARGIN: f32 = 24.0;

/// 贴边距离按可见卡片计算，扣除窗口的抗锯齿余量。
fn mini_edge_inset() -> f32 {
    (MINI_MARGIN - chrome::WINDOW_PAD).max(0.0)
}

/// 设置页左侧分组导航的宽度；与配置页的两栏断点保持一致。
const SETTINGS_RAIL_W: f32 = 216.0;
const SETTINGS_TWO_COL_MIN: f32 = 760.0;

/// What the main window is showing. Configuration used to open a second
/// viewport; keeping it as a route means one window, one titlebar, and a back
/// path that is always on screen.
#[derive(Clone)]
enum Route {
    Home,
    Config(DeviceId),
    Settings,
}

/// 影响窗口轮廓与投影外观的输入；这些值不变时不必每帧重查 Win32 窗口几何。
#[derive(Clone, Copy, PartialEq)]
struct ShellShapeKey {
    mode: RunMode,
    maximized: bool,
    scale_bits: u32,
    dark: bool,
    focused: bool,
}

/// 设置页的分组。系统指针改的是 Windows 全局，单独一组，避免和应用自身
/// 的行为混在一起。
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum SettingsSection {
    #[default]
    Appearance,
    Behavior,
    Devices,
    System,
}

impl SettingsSection {
    const ALL: [Self; 4] = [
        Self::Appearance,
        Self::Behavior,
        Self::Devices,
        Self::System,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Appearance => "外观",
            Self::Behavior => "应用行为",
            Self::Devices => "设备检测",
            Self::System => "系统指针",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Appearance => "主题与配色",
            Self::Behavior => "自启动与桌面浮窗",
            Self::Devices => "重新扫描外设",
            Self::System => "Windows 指针与滚轮",
        }
    }
}

pub struct Panel {
    manager: DeviceManager,
    cfg: Config,
    applied_theme: Option<ThemeMode>,
    settings_section: SettingsSection,
    route: Route,
    /// When the current page was entered, so it can settle in instead of
    /// snapping into place.
    page_entered: Instant,
    /// 配置页的进入序号。DPI 输入草稿按它分代：离开再回来时旧草稿自动失效。
    page_serial: u64,
    tray: Option<Tray>,
    tray_inbox: Arc<Mutex<Vec<TrayAction>>>,
    autostart: bool,
    quitting: bool,
    error: Option<(String, Instant)>,
    /// 设置页最近一次导出诊断报告的结果（成功路径或错误说明）与生成时刻。
    /// 带时间戳是为了让提示自己消失：导出成功不需要用户再操作一次。
    diag_notice: Option<(String, Instant)>,
    /// 后台导出诊断报告的结果通道。枚举会逐个打开 HID 接口并写文件，
    /// 慢速蓝牙/多接口设备上不是一帧能完成的量，不能卡在渲染回调里。
    diag_export_rx: Option<Receiver<Result<PathBuf, String>>>,
    /// 配置页的浮层设备错误：最近一次展示的消息与首次出现时间。设备离线
    /// 提示不经过它——离线是持续状态，浮层画到恢复在线为止。
    err_toast: Option<ErrToast>,
    /// Native handle of this window, kept so the frame style can be stripped.
    hwnd: Option<isize>,
    /// Height we last asked the window to be while in mini mode, so the resize
    /// command is only sent when the content really changed size.
    mini_h: f32,
    /// Whether the widget has been placed once this run.
    mini_placed: bool,
    /// 下一次 `logic` 需要检查浮窗是否长出了屏幕（高度刚变过）。
    mini_clamp: bool,
    /// 当前外壳的任务栏图标是否已隐藏；`None` 表示还没同步过。
    taskbar_hidden: Option<bool>,
    /// 窗口所在显示器的**工作区**（点，虚拟桌面绝对坐标）。
    ///
    /// 用工作区而不是整块显示器：任务栏占据的那几十像素不算可用空间。
    /// 拿整块显示器算，主窗口会偏下，浮窗贴到底部时会压住任务栏。
    /// egui 只给 `monitor_size`，没有原点；多屏时还得靠系统给的工作区原点。
    work_area: Option<egui::Rect>,
    /// 上次同步外壳轮廓时的输入；相同就跳过每帧的 Win32 几何查询。
    shape_key: Option<ShellShapeKey>,
    /// 上次查询工作区时的窗口外框与缩放；窗口没动就不重复问系统。
    work_area_key: Option<(egui::Rect, u32)>,
}

impl Panel {
    /// 初始化字体、窗口外壳与设备状态，保留既有启动行为。
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = &cc.egui_ctx;
        theme::install_fonts(ctx);
        let hwnd = window_shell(cc);
        let mut cfg = config::load();
        // 与 main.rs 的视口创建保持一致：启动即浮窗，不读取上次保存的模式。
        cfg.mode = RunMode::Mini;
        // 旧版本存的是逻辑坐标：先按当前缩放换算成物理像素，之后就一直用
        // 物理像素。这次换算只是近似（不知道当时的缩放），但从此不会再漂。
        if !cfg.pos_is_physical {
            let scale = ctx.pixels_per_point();
            cfg.main_pos = cfg.main_pos.map(|p| to_physical(p, scale));
            cfg.mini_pos = cfg.mini_pos.map(|p| to_physical(p, scale));
            cfg.pos_is_physical = true;
        }
        // 显示器/分辨率可能变过：上次保存的坐标若已经不在任何一块屏上，
        // 启动后窗口就再也找不回来（浮窗尤其致命，托盘里没有"重置位置"）。
        if let Some(pos) = cfg.main_pos {
            let size = cfg.main_size.map(|[w, h]| vec2(w, h)).unwrap_or(MAIN_SIZE);
            if !is_reachable(ctx, to_points(pos, ctx.pixels_per_point()), size) {
                cfg.main_pos = None;
            }
        }
        if let Some(pos) = cfg.mini_pos {
            let size = mini::window_size(mini::WIDTH, mini::height(1));
            if !is_reachable(ctx, to_points(pos, ctx.pixels_per_point()), size) {
                cfg.mini_pos = None;
            }
        }
        theme::apply(ctx, cfg.theme);
        let manager = DeviceManager::new(ctx);

        let mut autostart_on = autostart::is_enabled();
        if autostart_on {
            // Rewrite the value so a renamed/moved exe still autostarts correctly.
            let _ = autostart::set_enabled(true);
        }
        autostart_on = autostart::is_enabled();

        let inbox = Arc::new(Mutex::new(Vec::new()));
        let mut error = None;
        let tray = match tray::install(
            ctx,
            cfg.theme == ThemeMode::Dark,
            autostart_on,
            cfg.mode == RunMode::Mini,
            inbox.clone(),
        ) {
            Ok(t) => Some(t),
            Err(e) => {
                error = Some((e, Instant::now()));
                cfg.mode = RunMode::Desktop;
                ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                None
            }
        };

        ctx.request_repaint();
        let applied_theme = Some(cfg.theme);
        let work_area = hwnd.and_then(|h| work_area_of(h, ctx.pixels_per_point()));
        let mut panel = Self {
            manager,
            cfg,
            applied_theme,
            settings_section: SettingsSection::default(),
            route: Route::Home,
            page_entered: Instant::now(),
            page_serial: 0,
            tray,
            tray_inbox: inbox,
            autostart: autostart_on,
            quitting: false,
            error,
            diag_notice: None,
            diag_export_rx: None,
            err_toast: None,
            hwnd,
            mini_h: 0.0,
            mini_placed: false,
            mini_clamp: false,
            taskbar_hidden: None,
            work_area,
            shape_key: None,
            work_area_key: None,
        };
        // The viewport builder only knows the mode it was created with; this
        // puts the window into the shell the config actually asks for.
        panel.apply_shell(ctx);
        panel
    }

    fn save(&mut self) {
        if let Err(e) = config::save(&self.cfg) {
            crate::log::line("ERROR", &format!("保存配置失败：{e}"));
            self.fail(e);
        }
    }

    /// 发起后台扫描。完成/失败时间由 DeviceManager 在结果合并时记录；
    /// 这里只负责叫醒界面，避免把“发起”误报成“完成”。
    fn do_rescan(&mut self, ctx: &egui::Context) {
        self.manager.rescan();
        ctx.request_repaint();
    }

    /// 后台生成诊断报告：枚举慢设备或写文件时界面保持可交互，结果在
    /// `logic` 里回收。线程起不来才退化为同步导出，和扫描的兜底一致。
    fn start_diag_export(&mut self, ctx: &egui::Context) {
        if self.diag_export_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("diagnose-export".into())
            .spawn(move || {
                let result = diagnose::export_metadata_report();
                let _ = tx.send(result);
                wake.request_repaint();
            });
        if let Err(e) = spawned {
            crate::log::line("WARN", &format!("启动诊断导出线程失败：{e}，改为同步导出"));
            match diagnose::export_metadata_report() {
                Ok(path) => {
                    self.diag_notice = Some((format!("已导出：{}", path.display()), Instant::now()))
                }
                Err(e) => {
                    self.diag_notice = None;
                    self.error = Some((e, Instant::now()));
                }
            }
            return;
        }
        self.diag_export_rx = Some(rx);
        self.diag_notice = Some(("正在生成诊断报告…".into(), Instant::now()));
    }

    /// 回收后台导出结果；通道断开说明线程没有把结果送回来。
    fn poll_diag_export(&mut self) {
        let Some(rx) = self.diag_export_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(path)) => {
                self.diag_export_rx = None;
                self.diag_notice = Some((format!("已导出：{}", path.display()), Instant::now()));
            }
            Ok(Err(e)) => {
                self.diag_export_rx = None;
                self.diag_notice = None;
                self.error = Some((e, Instant::now()));
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.diag_export_rx = None;
                self.diag_notice = None;
                self.error = Some(("导出线程中断，诊断报告没有生成".into(), Instant::now()));
            }
        }
    }

    fn fail(&mut self, msg: String) {
        self.error = Some((msg, Instant::now()));
    }

    /// 首次读到某台鼠标的 DPI 档位时记下来，作为配置页“恢复初始值”的基线。
    ///
    /// 键换成“容器 + 型号 + 实例编号”之后，旧版本按 `id|model` 存的基线会
    /// 查不到。这时不能把“查不到”当成“新设备”去采集当前档位——用户改过的值
    /// 一旦被记成出厂值，“恢复初始值”就失效了。旧键有值就搬过来。
    fn capture_dpi_baselines(&mut self) {
        // 两阶段：先只读设备列表收集候选，再改配置。遍历 manager 的同时
        // 不能可变借用 cfg。
        let pending: Vec<(String, Option<String>, Vec<u16>)> = self
            .manager
            .list()
            .iter()
            .filter_map(|e| {
                dpi_baseline_candidate(
                    &e.info,
                    e.state.snap.as_deref()?,
                    e.is_receiver_bound(),
                    &self.cfg.dpi_baseline,
                )
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        for (key, legacy, dpi) in pending {
            if let Some(legacy) = legacy {
                if adopt_legacy_baseline(&mut self.cfg.dpi_baseline, &legacy, &key, dpi.len()) {
                    continue;
                }
            }
            self.cfg.dpi_baseline.insert(key, dpi);
        }
        self.save();
    }

    fn toggle_theme(&mut self, ctx: &egui::Context) {
        self.cfg.theme = match self.cfg.theme {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
        };
        theme::apply(ctx, self.cfg.theme);
        self.applied_theme = Some(self.cfg.theme);
        if let Some(tray) = &self.tray {
            tray.set_theme_dark(self.cfg.theme == ThemeMode::Dark);
        }
        self.save();
        ctx.request_repaint();
    }

    fn set_autostart(&mut self, ctx: &egui::Context, enabled: bool) {
        match autostart::set_enabled(enabled) {
            Ok(()) => {
                self.autostart = enabled;
                if let Some(tray) = &self.tray {
                    tray.set_autostart(enabled);
                }
            }
            Err(e) => {
                self.fail(e);
                // muda 点击时已把勾选翻过去了；注册表没写成就要把它拨回来，
                // 否则菜单会一直显示与实际相反的状态。
                if let Some(tray) = &self.tray {
                    tray.set_autostart(self.autostart);
                }
            }
        }
        ctx.request_repaint();
    }

    /// Remember where and how big the main window was, so leaving the widget
    /// puts the user back exactly where they were. A maximized window is left
    /// out: its rect is the whole screen, and restoring that as a normal size
    /// would give a full-screen window with no title bar state.
    fn remember_main(&mut self, ctx: &egui::Context) {
        let scale = ctx.pixels_per_point();
        // 位置和尺寸必须从同一帧、同一次读取里一起拿到：一个缺失就整块跳过。
        // 分开写会留下“新位置配旧尺寸”的混合几何，下次恢复出来既不是原来的
        // 大小，也不是原来的位置。
        let Some((pos, size)) = ctx.input(|i| {
            let viewport = i.viewport();
            if viewport.maximized.unwrap_or(false) {
                return None;
            }
            // 位置用外框、尺寸用客户区：恢复时分别对应 OuterPosition 和
            // InnerSize，量纲对不上就会随边框厚度漂移。
            let outer = viewport.outer_rect?;
            let inner = viewport.inner_rect?;
            Some((
                to_physical([outer.left(), outer.top()], scale),
                [inner.width(), inner.height()],
            ))
        }) else {
            return;
        };
        self.cfg.main_pos = Some(pos);
        self.cfg.main_size = Some(size);
    }

    fn show_main(&mut self, ctx: &egui::Context) {
        // A minimized window stays minimized through `Focus`: without an
        // explicit restore, "打开主界面" from the tray would silently do
        // nothing whenever the workbench had been minimized to the taskbar.
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        if self.cfg.mode == RunMode::Desktop {
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            return;
        }
        self.cfg.mode = RunMode::Desktop;
        self.save();
        // Leave whatever the widget was sitting on as its parking spot.
        if let Some(t) = &self.tray {
            t.set_mini(false);
        }
        self.apply_shell(ctx);
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
    }

    fn go_mini(&mut self, ctx: &egui::Context) {
        if self.cfg.mode == RunMode::Mini {
            // muda 的勾选项在点击时自己翻转，这里补一次，否则菜单上的
            // "桌面浮窗"会显示成未勾选，而窗口其实还是浮窗。
            if let Some(t) = &self.tray {
                t.set_mini(true);
            }
            return;
        }
        self.remember_main(ctx);
        // Next time the big window comes back it should open on the workbench,
        // not on a page for a device that may have been unplugged meanwhile.
        self.route = Route::Home;
        self.cfg.mode = RunMode::Mini;
        self.mini_placed = false;
        self.save();
        if let Some(t) = &self.tray {
            t.set_mini(true);
        }
        self.apply_shell(ctx);
    }

    fn mini_height(&self) -> f32 {
        // 浮窗只列在线设备，高度跟着在线数量走，而不是设备总数。
        mini::height(mini::online_only(self.manager.list()).len())
    }

    /// Where the main window should sit: last time's spot if it is still on
    /// screen, otherwise centred in the work area of the monitor the widget
    /// currently lives on. Coming back from the widget the window is still
    /// parked in the corner the widget was in, and growing it there would push
    /// most of it off the desktop.
    fn main_position(&self, ctx: &egui::Context) -> Option<egui::Pos2> {
        let size = self
            .cfg
            .main_size
            .map(|[w, h]| vec2(w, h))
            .unwrap_or(MAIN_SIZE);
        // 窗口坐标是跨显示器的绝对坐标，不能拿"当前显示器尺寸"去夹：一块
        // 1920 宽的副屏上的窗口在 x=2000，夹回 [0, 1800] 会把它拽回主屏。
        // 只有标题栏完全跑出所有屏幕（原来那块屏被拔掉了）才回到中央。
        //
        // 居中必须带上工作区原点：副屏的原点可能是 (1920, 0) 甚至负数，
        // 只按尺寸算会把窗口放到主屏中央。拿不到工作区时退回旧算法。
        let centered = match self.work_area {
            Some(r) => {
                // 窗口可能比当前工作区还大（换了更小的屏幕）。纯居中会把
                // 标题栏推到屏幕上沿之外，用户既抓不到也拖不回来；至少把
                // 卡片顶部夹在工作区内，保证标题栏可达。
                let min_y = r.top() - chrome::WINDOW_PAD;
                let max_y = (r.bottom() - chrome::WINDOW_PAD - chrome::BAR_H).max(min_y);
                egui::pos2(
                    r.left() + (r.width() - size.x) / 2.0,
                    (r.top() + (r.height() - size.y) / 2.0).clamp(min_y, max_y),
                )
            }
            None => {
                let monitor = ctx.input(|i| i.viewport().monitor_size)?;
                egui::pos2((monitor.x - size.x) / 2.0, (monitor.y - size.y) / 2.0)
            }
        };
        let Some(saved) = self.cfg.main_pos else {
            return Some(centered);
        };
        let pos = to_points(saved, ctx.pixels_per_point());
        Some(if is_reachable(ctx, pos, size) {
            pos
        } else {
            centered
        })
    }

    /// Push the window shape for the current mode. One window, two shells —
    /// no second native window, no hidden state to get stuck in.
    fn apply_shell(&mut self, ctx: &egui::Context) {
        match self.cfg.mode {
            RunMode::Desktop => {
                ctx.send_viewport_cmd(ViewportCommand::WindowLevel(WindowLevel::Normal));
                ctx.send_viewport_cmd(ViewportCommand::Resizable(true));
                ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(MAIN_MIN));
                ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(Vec2::splat(MAIN_MAX)));
                let size = self
                    .cfg
                    .main_size
                    .map(|[w, h]| vec2(w, h))
                    .unwrap_or(MAIN_SIZE);
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
                if let Some(pos) = self.main_position(ctx) {
                    ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
                }
            }
            RunMode::Mini => {
                let h = self.mini_height();
                let size = mini::window_size(mini::WIDTH, h);
                // winit 不会自己退出最大化/最小化：从最大化状态点"收起为浮窗"，
                // 窗口仍是 maximized，浮窗会以整屏尺寸铺开；此时再把 Min/Max 内
                // 尺寸钉成 340×N 也救不回来，必须先还原。
                ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(ViewportCommand::Maximized(false));
                ctx.send_viewport_cmd(ViewportCommand::WindowLevel(if self.cfg.mini_pinned {
                    WindowLevel::AlwaysOnTop
                } else {
                    WindowLevel::Normal
                }));
                ctx.send_viewport_cmd(ViewportCommand::Resizable(false));
                // Pin min and max to the exact size: the widget sizes itself to
                // its content and must not be dragged into a different shape.
                ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(size));
                ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(size));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
                self.mini_h = h;
                // 位置是上一次留下的：设备数量可能变过，下一帧按真实窗口
                // 矩形再校正一次，避免卡片长出屏幕。
                self.mini_clamp = true;
                if let Some(pos) = self.cfg.mini_pos {
                    ctx.send_viewport_cmd(ViewportCommand::OuterPosition(to_points(
                        pos,
                        ctx.pixels_per_point(),
                    )));
                }
            }
        }
        ctx.request_repaint();
    }

    /// Windows 10 paints a 1px hairline in the system's light/dark colour
    /// around any top-level window that carries a caption or border frame, and
    /// offers no attribute to switch it off (the Windows 11 `DWMWA_*` ones are
    /// rejected). Dropping those style bits leaves the window without a frame
    /// for the compositor to decorate, so the only outline left is the one the
    /// UI paints.
    ///
    /// `WS_SIZEBOX` is kept: winit starts an edge resize by posting
    /// `WM_NCLBUTTONDOWN`, which the OS only acts on when the window declares a
    /// sizing border.
    ///
    /// winit rewrites the whole style whenever its own flags change (shell
    /// switch, pin, resize), so this runs once a frame; it returns immediately
    /// once the style is already bare.
    fn strip_window_frame(&self) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE,
            SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_BORDER,
            WS_CAPTION, WS_EX_WINDOWEDGE,
        };

        let Some(hwnd) = self.hwnd else {
            return;
        };
        let hwnd = hwnd as *mut core::ffi::c_void;
        // SAFETY: `hwnd` is this app's window; the calls only rewrite its own
        // style bits, and the GL surface survives a frame refresh.
        unsafe {
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            // `WS_POPUP` is deliberately not set: it would take the shell out
            // of the taskbar and Alt+Tab, which is the opposite of what the
            // workbench is for.
            let bare = style & !(WS_CAPTION | WS_BORDER);
            let bare_ex = ex & !WS_EX_WINDOWEDGE;
            if style == bare && ex == bare_ex {
                return;
            }
            SetWindowLongPtrW(hwnd, GWL_STYLE, bare as isize);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, bare_ex as isize);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    /// 同步可见轮廓与外部阴影，最大化时清除圆角和阴影。
    fn sync_shell_shape(&self, ctx: &egui::Context) {
        use std::sync::atomic::Ordering;

        let Some(hwnd) = self.hwnd else {
            return;
        };
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let (pad, radius) = match (self.cfg.mode, maximized) {
            (RunMode::Desktop, true) => (0.0, 0.0),
            _ => (chrome::WINDOW_PAD, chrome::WINDOW_RADIUS as f32),
        };
        let scale = ctx.pixels_per_point();
        let pad_px = pad * scale;
        let radius_px = radius * scale;

        CARD_INSET.store(pad_px.to_bits(), Ordering::Relaxed);
        CARD_RADIUS_PX.store(radius_px.to_bits(), Ordering::Relaxed);
        let hwnd = hwnd as *mut core::ffi::c_void;
        apply_card_region(hwnd);
        if !crate::shadow::attached() {
            return;
        }
        crate::shadow::follow(
            hwnd,
            pad_px,
            radius_px,
            scale,
            theme::palette(self.cfg.theme).dark,
            ctx.input(|i| i.focused),
        );
    }

    /// 浮窗只留托盘图标，主界面恢复任务栏按钮。winit 的运行时接口走
    /// ITaskbarList，不会去碰窗口样式，因此和 `strip_window_frame` 不冲突。
    fn sync_taskbar(&mut self, frame: &eframe::Frame) {
        let hide = self.cfg.mode == RunMode::Mini;
        if self.taskbar_hidden == Some(hide) {
            return;
        }
        let Some(window) = frame.winit_window() else {
            return;
        };
        use winit::platform::windows::WindowExtWindows as _;
        window.set_skip_taskbar(hide);
        self.taskbar_hidden = Some(hide);
    }

    /// 记住窗口当前所在显示器的工作区。`main_position` / `place_mini` 的
    /// 居中与贴边都要用到它，而 egui 的 viewport 只给尺寸。
    fn track_work_area(&mut self, ctx: &egui::Context) {
        let Some(outer) = ctx.input(|i| i.viewport().outer_rect) else {
            return;
        };
        let key = (outer, ctx.pixels_per_point().to_bits());
        if self.work_area_key == Some(key) && self.work_area.is_some() {
            return;
        }
        self.work_area_key = Some(key);
        if let Some(hwnd) = self.hwnd {
            if let Some(rect) = work_area_of(hwnd, ctx.pixels_per_point()) {
                self.work_area = Some(rect);
            }
        }
    }

    /// 浮窗按内容长高后，如果底边越过工作区就整体上移。
    ///
    /// 首次启动时设备列表由后台扫描补齐，卡片会在窗口已经摆好之后才长高；
    /// 不夹一下，绑定在右下角的浮窗就会压到任务栏上。
    fn keep_mini_on_screen(&self, ctx: &egui::Context, h: f32) {
        let Some(area) = self.work_area else {
            return;
        };
        let Some(r) = ctx.input(|i| i.viewport().outer_rect) else {
            return;
        };
        let edge = mini_edge_inset();
        let size = mini::window_size(mini::WIDTH, h);
        let overflow = (r.top() + size.y) - (area.bottom() - edge);
        if overflow > 0.0 {
            let y = (r.top() - overflow).max(area.top() + edge);
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(egui::pos2(r.left(), y)));
        }
    }

    fn set_pinned(&mut self, ctx: &egui::Context, pinned: bool) {
        self.cfg.mini_pinned = pinned;
        self.save();
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(if pinned {
            WindowLevel::AlwaysOnTop
        } else {
            WindowLevel::Normal
        }));
        ctx.request_repaint();
    }

    /// First run with the widget: park its visible card near the bottom-right
    /// corner of the work area, where it does not cover anything the user is
    /// doing and does not sit on top of the taskbar.
    fn place_mini(&mut self, ctx: &egui::Context) {
        if self.mini_placed || self.cfg.mini_pos.is_some() {
            self.mini_placed = true;
            return;
        }
        // 和主窗口一样，锚点要带工作区原点：只在主屏右下角摆浮窗，在
        // 多屏机器上会把它放到离用户当前屏幕很远的地方。
        let area = self.work_area.or_else(|| {
            ctx.input(|i| i.viewport().monitor_size)
                .map(|m| egui::Rect::from_min_size(egui::Pos2::ZERO, m))
        });
        let Some(area) = area else {
            return;
        };
        let h = mini::window_size(mini::WIDTH, self.mini_height());
        // 贴边量按可见卡片算：窗口四周的透明投影不计入边距，否则卡片
        // 看起来会比 MINI_MARGIN 更往里缩。
        let edge = mini_edge_inset();
        let pos = egui::pos2(
            (area.right() - h.x - edge).max(area.left() + edge),
            (area.bottom() - h.y - edge).max(area.top() + edge),
        );
        self.cfg.mini_pos = Some(to_physical([pos.x, pos.y], ctx.pixels_per_point()));
        self.mini_placed = true;
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
        ctx.request_repaint();
    }

    /// Remember where the widget was dropped. Sampling the window rect every
    /// frame looked simpler but records the transient positions the OS reports
    /// while the window is being created or moved, so it is done once, on
    /// release.
    fn remember_mini_pos(&mut self, ctx: &egui::Context) {
        let Some(r) = ctx.input(|i| i.viewport().outer_rect) else {
            return;
        };
        let pos = to_physical([r.left(), r.top()], ctx.pixels_per_point());
        if self.cfg.mini_pos != Some(pos) {
            self.cfg.mini_pos = Some(pos);
            self.save();
        }
    }

    /// 显示器布局变化后把窗口搬回当前屏幕：主界面居中，浮窗回到工作区右下角。
    fn reset_window_position(&mut self, ctx: &egui::Context) {
        self.cfg.main_pos = None;
        self.cfg.mini_pos = None;
        self.save();
        match self.cfg.mode {
            RunMode::Desktop => self.apply_shell(ctx),
            RunMode::Mini => {
                self.mini_placed = false;
                self.place_mini(ctx);
            }
        }
        ctx.request_repaint();
    }

    fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        if self.cfg.mode == RunMode::Desktop {
            // 从托盘直接退出时不会经过 go_mini，几何要在这里补记一次。
            self.remember_main(ctx);
        }
        self.save();
        // 采集线程的收尾放到 `on_exit`：在这里同步等待会让窗口在最长 6 秒内
        // 不重绘、不响应，系统关机时还可能被优先杀掉。`on_exit` 在窗口关闭
        // 之后执行，等待不再阻塞用户可见的界面。
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn go_home(&mut self) {
        self.route = Route::Home;
        self.err_toast = None;
    }

    fn drain_tray(&mut self, ctx: &egui::Context) {
        let actions: Vec<TrayAction> = {
            // 同 tray.rs：托盘回调线程 panic 后锁中毒时不能跟着 panic。
            let mut queue = self.tray_inbox.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *queue)
        };
        for action in actions {
            match action {
                TrayAction::ShowDesktop => self.show_main(ctx),
                TrayAction::EnterMini => self.go_mini(ctx),
                TrayAction::ToggleTheme => self.toggle_theme(ctx),
                TrayAction::ToggleAutostart => {
                    let next = !self.autostart;
                    self.set_autostart(ctx, next);
                }
                TrayAction::Rescan => {
                    self.do_rescan(ctx);
                }
                TrayAction::Quit => self.quit(ctx),
            }
        }
    }

    fn open_config(&mut self, id: &DeviceId) {
        if self.manager.entry(id).is_some() {
            self.page_entered = Instant::now();
            self.page_serial = self.page_serial.wrapping_add(1);
            // 换设备后旧设备的失败原因与新页面无关，直接不展示。
            self.err_toast = None;
            self.route = Route::Config(id.clone());
        }
    }

    fn open_settings(&mut self) {
        if !matches!(self.route, Route::Settings) {
            self.page_entered = Instant::now();
            self.err_toast = None;
            self.route = Route::Settings;
        }
    }

    /// Device configuration as a page inside the main window. The page keeps
    /// the titlebar (with its back arrow) and its own scroll position per
    /// device, so returning to a device resumes where the user left off.
    fn show_config_page(&mut self, ui: &mut Ui, id: &DeviceId, p: &'static theme::Palette) {
        let receiver_bound = self
            .manager
            .entry(id)
            .is_some_and(|e| e.is_receiver_bound());
        let entry = self
            .manager
            .entry(id)
            .map(|e| (e.info.clone(), e.state.clone()));
        // 基线必须与屏幕上显示的 DPI 来自同一次读取：换配后首帧快照到达之前，
        // `info` 可能还留着上一只鼠标的实例编号，这时宁可不显示“初始值”，
        // 也不能把别人的出厂档位当成这只鼠标的。
        let baseline = entry.as_ref().and_then(|(info, state)| {
            let snap = state.snap.as_ref()?;
            if receiver_bound && !receiver_baseline_ready(info, snap) {
                return None;
            }
            if !baseline_matches(info, snap) {
                return None;
            }
            self.cfg.dpi_baseline.get(&dpi_baseline_key(info)).cloned()
        });

        // A short settle-in: the page drifts up from where the card sat, which
        // reads as a push rather than a hard cut between two screens.
        let t = (self.page_entered.elapsed().as_secs_f32() / 0.16).clamp(0.0, 1.0);
        let ease = 1.0 - (1.0 - t).powi(3);
        if t < 1.0 {
            ui.ctx().request_repaint();
        }

        let mut cmds = Vec::new();
        let mut back = false;
        let mut rescan = false;

        ui.add_space((1.0 - ease) * 8.0);
        match &entry {
            Some((info, state)) => {
                cmds = config_page::view(
                    ui,
                    p,
                    info,
                    state,
                    baseline.as_deref(),
                    id,
                    self.page_serial,
                )
                .cmds;
            }
            None => {
                let action = config_page::missing(ui, p);
                back = action.back;
                rescan = action.rescan;
            }
        }

        // 断开/写入失败的浮层提示。以前是滚动内容顶部的一块文档流通知，
        // 跟着设备状态偶发地插入又消失，把视口下方的内容顶下又顶回——
        // 用户停在 LOD/防抖这类行上不动，光标下的控件却换了，看起来就像
        // 页面自己跳了一下。浮层画在前景层、不占布局，谁出现谁消失都不
        // 再移动页面内容，而且始终钉在页首，滚动到哪里都看得见。
        let mut toast: Option<(&str, String, f32)> = None;
        if let Some((_, state)) = &entry {
            if let Link::Offline(err) = &state.link {
                // 离线是持续状态：一直显示到恢复在线为止，不做淡出。
                toast = Some(("设备已断开", err.clone(), 1.0));
            } else {
                if let Some(err) = &state.last_error {
                    // 只有换了一条错误才重新起算。同一条错误还在
                    // `last_error` 里挂着时保持原计时，否则每帧刷新一次
                    // `at`，提示永远走不完淡出（见 `ErrToast::done`）。
                    if toast_needs_restart(self.err_toast.as_ref().map(|t| t.msg.as_str()), err) {
                        self.err_toast = Some(ErrToast {
                            msg: err.clone(),
                            at: Instant::now(),
                            done: false,
                        });
                    }
                    if let Some(t) = self.err_toast.as_mut() {
                        if !t.done && toast_alpha(t.at.elapsed()).is_none() {
                            t.done = true;
                        }
                    }
                    if let Some(t) = self.err_toast.as_ref().filter(|t| !t.done) {
                        if let Some(alpha) = toast_alpha(t.at.elapsed()) {
                            if alpha < 1.0 {
                                ui.ctx().request_repaint_after(Duration::from_millis(50));
                            }
                            toast = Some(("操作失败", t.msg.clone(), alpha));
                        }
                    }
                }
            }
        }
        if let Some((title, body, alpha)) = toast {
            config_page::toast_overlay(ui, p, title, &body, alpha);
        }

        // 这份状态是帧初的副本；先放掉它，`send` 里的 `Arc::make_mut` 才能
        // 原地改快照，而不是为了一个字段再复制整份（含 DPI 表）。
        drop(entry);

        if rescan {
            self.do_rescan(ui.ctx());
        }
        if back {
            self.go_home();
        }
        if !cmds.is_empty() {
            // 用户又动了一次手：同一条错误允许再提示一遍（见 `ErrToast::done`）。
            self.err_toast = None;
        }
        for cmd in cmds {
            self.manager.send(id, cmd);
        }
    }

    /// 设置页：左分组导航、右内容，和配置页共用同一套两栏外壳。系统级
    /// 设置单独成组，不再和应用自身的行为挤在同一列里。
    fn settings_page(&mut self, ui: &mut Ui, ctx: &egui::Context, p: &'static theme::Palette) {
        // 页面身份由标题栏承担（见 desktop_ui 的 title/subtitle），内容区
        // 不再重复同名标题。
        let scanning = self.manager.is_scanning();
        let device_count = self.manager.list().len();

        if ui.available_width() >= SETTINGS_TWO_COL_MIN {
            let body_h = ui.available_height();
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    Vec2::new(SETTINGS_RAIL_W, body_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(SETTINGS_RAIL_W);
                        self.settings_rail(ui, p);
                    },
                );
                ui.add_space(18.0);
                let right_w = ui.available_width();
                ui.allocate_ui_with_layout(
                    Vec2::new(right_w, body_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(right_w);
                        // 只有内容列滚动：分组导航与版本号始终留在原地。
                        // 分组各记各的滚动位置，切换后不会停在上一个分组
                        // 滚到一半的空白处。
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .id_salt(("settings-scroll", self.settings_section as u8))
                            .show(ui, |ui| {
                                self.settings_content(ui, ctx, p, scanning, device_count);
                                ui.add_space(8.0);
                            });
                    },
                );
            });
        } else {
            // 窄窗口退回单列：分组变成一行胶囊，内容接在下面。
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .id_salt(("settings-scroll", self.settings_section as u8))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for section in SettingsSection::ALL {
                            if chip(ui, p, section.title(), self.settings_section == section)
                                .clicked()
                            {
                                self.settings_section = section;
                            }
                        }
                    });
                    ui.add_space(14.0);
                    self.settings_content(ui, ctx, p, scanning, device_count);
                    ui.add_space(16.0);
                    ui.label(
                        RichText::new(concat!("PeriphHub ", env!("CARGO_PKG_VERSION")))
                            .size(11.0)
                            .color(p.subtle),
                    );
                });
        }
    }

    fn settings_rail(&mut self, ui: &mut Ui, p: &theme::Palette) {
        for section in SettingsSection::ALL {
            let selected = self.settings_section == section;
            if settings_nav(ui, p, section.title(), section.hint(), selected) {
                self.settings_section = section;
            }
        }
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.add_space(12.0);
            ui.label(
                RichText::new(concat!("版本 ", env!("CARGO_PKG_VERSION")))
                    .size(11.0)
                    .color(p.subtle),
            );
            ui.add_space(2.0);
            ui.label(
                RichText::new("PeriphHub")
                    .size(11.0)
                    .strong()
                    .color(p.subtle),
            );
        });
    }

    fn settings_content(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        p: &theme::Palette,
        scanning: bool,
        device_count: usize,
    ) {
        match self.settings_section {
            SettingsSection::Appearance => {
                card(ui, p, |ui| {
                    section_heading(ui, p, "外观", "选择更适合当前环境的界面主题");
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        let dark = self.cfg.theme == ThemeMode::Dark;
                        if chip(ui, p, "深色模式", dark).clicked() && !dark {
                            self.toggle_theme(ctx);
                        }
                        if chip(ui, p, "浅色模式", !dark).clicked() && dark {
                            self.toggle_theme(ctx);
                        }
                    });
                });
            }
            SettingsSection::Behavior => {
                card(ui, p, |ui| {
                    section_heading(ui, p, "应用行为", "管理启动方式和后台运行状态");
                    ui.add_space(12.0);
                    toggle_row(
                        ui,
                        p,
                        "开机自启动",
                        "登录 Windows 后自动启动，开机就能看到设备电量",
                        "常驻开启",
                        self.autostart,
                        |v| {
                            self.set_autostart(ctx, v);
                        },
                    );
                    ui.add_space(10.0);
                    divider(ui, p);
                    ui.add_space(10.0);
                    split_row(
                        ui,
                        |ui| {
                            if chip(ui, p, "收起为浮窗", false).clicked() {
                                self.go_mini(ctx);
                            }
                        },
                        |ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(RichText::new("桌面浮窗").size(13.0).color(p.text));
                                ui.label(
                                    RichText::new("变成小窗常驻桌面，关闭主界面也能看到状态")
                                        .size(12.0)
                                        .color(p.dim),
                                );
                            });
                        },
                    );
                    ui.add_space(10.0);
                    divider(ui, p);
                    ui.add_space(10.0);
                    split_row(
                        ui,
                        |ui| {
                            if chip(ui, p, "重置位置", false)
                                .on_hover_text("显示器布局变化后把窗口移回当前屏幕")
                                .clicked()
                            {
                                self.reset_window_position(ctx);
                            }
                        },
                        |ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(RichText::new("窗口位置").size(13.0).color(p.text));
                                ui.label(
                                    RichText::new("主界面居中、浮窗回到右下角")
                                        .size(12.0)
                                        .color(p.dim),
                                );
                            });
                        },
                    );
                });
            }
            SettingsSection::Devices => {
                card(ui, p, |ui| {
                    section_heading(ui, p, "设备检测", "重新检测已连接的外设");
                    ui.add_space(12.0);
                    split_row(
                        ui,
                        |ui| {
                            ui.add_enabled_ui(!scanning, |ui| {
                                if chip(
                                    ui,
                                    p,
                                    if scanning {
                                        "扫描中…"
                                    } else {
                                        "重新扫描"
                                    },
                                    false,
                                )
                                .on_hover_text("重新检测已连接的外设（F5 或 Ctrl+R）")
                                .clicked()
                                {
                                    self.do_rescan(ctx);
                                }
                            });
                        },
                        |ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(RichText::new("当前已发现").size(13.0).color(p.text));
                                ui.label(
                                    RichText::new(format!("{device_count} 台设备"))
                                        .size(12.0)
                                        .color(p.dim),
                                );
                            });
                        },
                    );
                    ui.add_space(10.0);
                    divider(ui, p);
                    ui.add_space(10.0);
                    split_row(
                        ui,
                        |ui| {
                            let exporting = self.diag_export_rx.is_some();
                            if chip(
                                ui,
                                p,
                                if exporting {
                                    "导出中…"
                                } else {
                                    "导出诊断报告"
                                },
                                false,
                            )
                            .on_hover_text(
                                "只读：只枚举设备身份，不发送厂商命令。\n需要逐帧原始报文时，退出程序后运行 PeriphHubDiagnose inspect。",
                            )
                            .clicked()
                            {
                                self.start_diag_export(ctx);
                            }
                        },
                        |ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(RichText::new("诊断报告").size(13.0).color(p.text));
                                ui.label(
                                    RichText::new("导出只读设备清单，反馈问题时附上")
                                        .size(12.0)
                                        .color(p.dim),
                                );
                            });
                        },
                    );
                    if let Some((msg, at)) = &self.diag_notice {
                        // 过期后不再绘制，由 `logic` 负责清空字段。
                        if at.elapsed() < DIAG_NOTICE_TTL {
                            ui.add_space(8.0);
                            ui.label(RichText::new(msg.as_str()).size(12.0).color(p.dim));
                        }
                    }
                });
            }
            // 系统指针改的是 Windows 全局设置，单独一组，语义上不与应用
            // 自身的行为混排；卡片内已带“换台电脑不会跟着走”的说明。
            SettingsSection::System => config_page::system_card(ui, p),
        }
    }

    fn error_strip(&mut self, ui: &mut Ui, p: &'static theme::Palette) {
        let Some((msg, at)) = &self.error else {
            return;
        };
        if at.elapsed() > Duration::from_secs(12) {
            self.error = None;
            return;
        }
        let msg = msg.clone();
        let color = p.danger;
        let mut dismissed = false;
        egui::Frame::new()
            .fill(Color32::from_rgba_unmultiplied(
                color.r(),
                color.g(),
                color.b(),
                20,
            ))
            .stroke(Stroke::new(1.0, color.gamma_multiply(0.4)))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                split_row(
                    ui,
                    |ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("忽略").size(12.0).color(p.dim))
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE),
                            )
                            .clicked()
                        {
                            dismissed = true;
                        }
                    },
                    |ui| {
                        // 任意长度的 Win32 错误都要换行，而不是挤掉“忽略”按钮。
                        ui.add(
                            egui::Label::new(RichText::new(msg.as_str()).size(12.0).color(color))
                                .wrap(),
                        );
                    },
                );
            });
        if dismissed {
            self.error = None;
        }
        ui.add_space(8.0);
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }
}

/// 设置页左侧的分组入口：选中态用强调色底和左侧竖条，悬停只做轻微提亮。
fn settings_nav(ui: &mut Ui, p: &theme::Palette, title: &str, hint: &str, selected: bool) -> bool {
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 58.0), egui::Sense::click());
    let hover =
        ui.ctx()
            .animate_value_with_time(resp.id, if resp.hovered() { 1.0 } else { 0.0 }, 0.08);
    if selected {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(10),
            theme::alpha(p.accent, if p.dark { 30 } else { 18 }),
        );
        ui.painter().rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(rect.left() + 7.0, rect.center().y - 9.0),
                egui::vec2(3.0, 18.0),
            ),
            CornerRadius::same(2),
            p.accent,
        );
    } else if hover > 0.001 {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(10),
            theme::alpha(p.chip_bg, (hover * 255.0) as u8),
        );
    }
    // 文字直接画在已分配的矩形里：若用子 Ui 放 Label，Label 的 hover 会
    // 盖住整行响应，鼠标移到文字上时悬停底色反而消失。
    let color = if selected { p.text } else { p.dim };
    let title_gal =
        ui.painter()
            .layout_no_wrap(title.to_owned(), egui::FontId::proportional(13.0), color);
    let hint_gal =
        ui.painter()
            .layout_no_wrap(hint.to_owned(), egui::FontId::proportional(11.0), p.subtle);
    let x = rect.left() + 16.0;
    let y = rect.center().y - (title_gal.size().y + 2.0 + hint_gal.size().y) / 2.0;
    ui.painter()
        .galley(egui::pos2(x, y), title_gal.clone(), color);
    ui.painter().galley(
        egui::pos2(x, y + title_gal.size().y + 2.0),
        hint_gal,
        p.subtle,
    );
    if resp.has_focus() {
        focus_ring(ui, rect, p, 10);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    activated(ui, &resp)
}

impl eframe::App for Panel {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.quitting {
            return;
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.cfg.mode == RunMode::Mini {
                // Alt+F4 on the widget means the same as its close button.
                self.quit(ctx);
                return;
            }
            // Closing the big window folds it back into the widget instead of
            // making the app disappear.
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.go_mini(ctx);
        }
        self.strip_window_frame();
        // 几何移动/缩放由窗口过程同步区域与投影；这里只在外观输入变化时
        // 才重查窗口状态，避免空闲或动画帧每帧做一组 Win32 查询。
        let shape_key = ShellShapeKey {
            mode: self.cfg.mode,
            maximized: ctx.input(|i| i.viewport().maximized.unwrap_or(false)),
            scale_bits: ctx.pixels_per_point().to_bits(),
            dark: self.cfg.theme == ThemeMode::Dark,
            focused: ctx.input(|i| i.focused),
        };
        if self.shape_key != Some(shape_key) {
            self.shape_key = Some(shape_key);
            self.sync_shell_shape(ctx);
        }
        self.track_work_area(ctx);
        self.drain_tray(ctx);
        self.sync_taskbar(frame);
        // 浮窗只读电量；主页摘要 20 秒一刷；配置页才需要 4 秒级全量读，
        // 避免每台设备在无关页面被频繁唤醒、反复访问 EEPROM。
        //
        // 因此浮窗里的 `snap` 只保证电量是新的：DPI、档位和其余寄存器都停在
        // 首次读取的时刻，按鼠标硬件键切档后不会跟着变。浮窗要显示这类值之前，
        // 必须先给它一个自己的轻量读取节奏，或者明确标成“上次读取值”，
        // 不能直接拿 `state.snap` 当当前值。
        // 窗口失焦（切到别的应用/最小化）时把配置页降级成摘要节奏：用户
        // 没在看，4 秒一次整扇区读取只会白白唤醒无线设备。重新获得焦点时
        // `set_read_mode` 会发一次 Refresh，立刻把页面追上。
        let window_focused = ctx.input(|i| i.focused);
        let read_mode = match (self.cfg.mode, &self.route) {
            (RunMode::Mini, _) => ReadMode::BatteryOnly,
            (RunMode::Desktop, Route::Config(_)) if window_focused => ReadMode::Full,
            (RunMode::Desktop, Route::Config(_)) => ReadMode::Summary,
            (RunMode::Desktop, _) => ReadMode::Summary,
        };
        let focused = match &self.route {
            Route::Config(id) => Some(id),
            _ => None,
        };
        self.manager.set_read_mode(read_mode, focused);
        if self.manager.poll() {
            // 基线只可能在"刚读到新快照"时出现，跟着 poll 的结果做就够了；
            // 以前每帧都扫一遍设备列表、为每台设备拼一次 key，纯属空转。
            // 扫描完成/失败时间由 manager 维护，自动与手动扫描共用。
            self.capture_dpi_baselines();
            ctx.request_repaint();
        }
        self.poll_diag_export();
        // 只采样一次 elapsed：到期判断和剩余时长各读一次的话，两次之间
        // 跨过 8 秒边界就会让下面的 Duration 相减下溢 panic。
        let notice_left = self
            .diag_notice
            .as_ref()
            .map(|(_, at)| DIAG_NOTICE_TTL.saturating_sub(at.elapsed()));
        match notice_left {
            Some(left) if left.is_zero() => self.diag_notice = None,
            // 提示到点要自己消失，不能等下一次输入才重绘。
            Some(left) => ctx.request_repaint_after(left),
            None => {}
        }
        // "Connecting" status dots breathe; give them frames to breathe in.
        // 扫描期间也保持短间隔：结果回来得再快，也要有下一帧才能合并进列表。
        let connecting = self
            .manager
            .list()
            .iter()
            .any(|e| matches!(e.state.link, Link::Connecting));
        let animating = connecting || self.manager.is_scanning();
        let mut after = if self.cfg.mode == RunMode::Mini {
            // 上一帧高度变过：这一帧窗口矩形已经更新，再决定要不要上移。
            if self.mini_clamp {
                self.mini_clamp = false;
                self.keep_mini_on_screen(ctx, self.mini_height());
            }
            let placed_now = !self.mini_placed;
            self.place_mini(ctx);
            // The widget is exactly as tall as its content; a device dropping
            // off the bus should shrink it rather than leave a gap.
            let h = self.mini_height();
            let resized = (h - self.mini_h).abs() > 0.5;
            if resized {
                let size = mini::window_size(mini::WIDTH, h);
                // 浮窗默认待在屏幕下半区：保留底边，让卡片向上长。否则启动后
                // 设备陆续上线，窗口会一路向下顶进任务栏，再被夹回来，看起来
                // 就是位置自己跳了一下。
                if !placed_now {
                    if let Some(r) = ctx.input(|i| i.viewport().outer_rect) {
                        let anchor_bottom =
                            self.work_area.is_none_or(|a| r.center().y > a.center().y);
                        if anchor_bottom {
                            let old = mini::window_size(mini::WIDTH, self.mini_h);
                            let y = r.top() + (old.y - size.y);
                            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(egui::pos2(
                                r.left(),
                                y,
                            )));
                        }
                    }
                }
                ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(size));
                ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(size));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
                self.mini_clamp = true;
                self.mini_h = h;
            } else if ctx.input(|i| i.pointer.any_released()) {
                // 高度刚变过时窗口还在旧位置，这帧记录会把重排前的坐标
                // 存进配置；跳过一帧，等稳定后再记。
                self.remember_mini_pos(ctx);
            }
            if animating {
                Duration::from_millis(140)
            } else {
                Duration::from_millis(600)
            }
        } else if animating {
            Duration::from_millis(120)
        } else {
            Duration::from_secs(1)
        };
        // 插拔通知正在等合并窗口：把重绘提前到窗口关闭那一刻，否则刚睡醒的
        // 一轮 1 秒等待会让"拔了就消失"慢到能看出来。
        if let Some(left) = self.manager.pending_scan_in() {
            after = after.min(left);
        }
        ctx.request_repaint_after(after);
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        if self.quitting {
            return;
        }
        let ctx = ui.ctx().clone();
        if self.applied_theme != Some(self.cfg.theme) {
            theme::apply(&ctx, self.cfg.theme);
            self.applied_theme = Some(self.cfg.theme);
        }
        let rescan_pressed = ctx.input(|i| {
            i.key_pressed(egui::Key::F5) || (i.modifiers.ctrl && i.key_pressed(egui::Key::R))
        });
        if rescan_pressed {
            self.do_rescan(&ctx);
        }
        let p = theme::palette(self.cfg.theme);
        match self.cfg.mode {
            RunMode::Mini => self.mini_ui(ui, p),
            RunMode::Desktop => self.desktop_ui(ui, &ctx, p),
        }
        // 本帧内刚切换外壳时立刻更新任务栏，不等下一次 logic。
        self.sync_taskbar(frame);
    }

    /// A transparent window background lets the widget's rounded card float;
    /// both shells paint their own opaque surface inside it.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        egui::Rgba::TRANSPARENT.to_array()
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save();
        // 正常退出走 quit()，这里兜住系统关机等直接结束进程的路径：等采集
        // 线程把待落盘的档位写完再走。已经收过尾时 entries 为空，立即返回。
        self.manager.shutdown();
    }
}

impl Panel {
    fn mini_ui(&mut self, ui: &mut Ui, p: &'static theme::Palette) {
        let ctx = ui.ctx().clone();
        let action = mini::view(ui, p, &self.manager, self.cfg.mini_pinned);
        if action.toggle_pin {
            let next = !self.cfg.mini_pinned;
            self.set_pinned(&ctx, next);
        }
        if action.toggle_theme {
            self.toggle_theme(&ctx);
        }
        if action.rescan {
            self.do_rescan(&ctx);
        }
        if let Some(id) = action.open_config {
            self.show_main(&ctx);
            self.open_config(&id);
        } else if action.open_settings {
            // 浮窗内直达设置：尤其覆盖默认启动即浮窗、没有设备可点配置页的场景。
            self.show_main(&ctx);
            self.open_settings();
        } else if action.open_main {
            self.show_main(&ctx);
        } else if action.quit {
            self.quit(&ctx);
        }
    }

    /// 统一主窗口留白和页面外壳，导航与浮窗切换沿用原有入口。
    fn desktop_ui(&mut self, ui: &mut Ui, ctx: &egui::Context, p: &'static theme::Palette) {
        let ctx = ctx.clone();
        // Escape 与返回箭头同义：设置页和配置页都在一个层级上，直接回工作台。
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !matches!(self.route, Route::Home) {
            self.go_home();
        }
        // Alt+← and the mouse back button both mean "leave this page".
        let back_pressed = ctx.input(|i| {
            (i.modifiers.alt && i.key_pressed(egui::Key::ArrowLeft))
                || i.pointer.button_pressed(egui::PointerButton::Extra1)
        });
        if back_pressed {
            self.go_home();
        }
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));

        let route = self.route.clone();
        let on_page = !matches!(route, Route::Home);
        // The titlebar carries the page identity now that there is no second
        // window title to do it.
        let (title, subtitle) = match &route {
            Route::Home => ("PeriphHub".to_string(), "外设中枢".to_string()),
            Route::Config(id) => self
                .manager
                .entry(id)
                .map(|e| {
                    (
                        format!("{} {}", e.info.brand, e.info.model),
                        e.info.connection.label().to_string(),
                    )
                })
                .unwrap_or_else(|| ("设备已移除".to_string(), "返回设备列表".to_string())),
            Route::Settings => (
                "设置".to_string(),
                "外观、应用行为与 Windows 指针".to_string(),
            ),
        };

        // 顶部轮廓只由标题栏绘制，避免两层羽化叠加让圆角变硬。
        let window = ui.max_rect();
        let pad = if maximized { 0.0 } else { chrome::WINDOW_PAD };
        let card = window.shrink(pad);
        let body = egui::Rect::from_min_max(
            egui::pos2(card.left(), card.top() + chrome::BAR_H - 1.0),
            card.max,
        );
        let bottom = if maximized { 0 } else { chrome::WINDOW_RADIUS };
        ui.painter().rect_filled(
            body,
            CornerRadius {
                nw: 0,
                ne: 0,
                sw: bottom,
                se: bottom,
            },
            p.bg,
        );
        let mut card_ui = ui.new_child(
            UiBuilder::new()
                .max_rect(card)
                .layout(Layout::top_down(Align::Min)),
        );
        card_ui.set_clip_rect(card);

        let bar = chrome::titlebar(
            &mut card_ui,
            p,
            chrome::Bar {
                title: &title,
                subtitle: Some(&subtitle),
                show_actions: true,
                window_buttons: true,
                maximized,
                back: on_page,
            },
        );
        if bar.minimize {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }
        if bar.maximize {
            ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
        }
        if bar.settings {
            if matches!(self.route, Route::Settings) {
                self.go_home();
            } else {
                self.open_settings();
            }
        }
        if bar.toggle_theme {
            self.toggle_theme(&ctx);
        }
        if bar.close || bar.mini {
            self.go_mini(&ctx);
        }
        if bar.back {
            self.go_home();
        }

        egui::Frame::new()
            .inner_margin(Margin {
                left: 28,
                right: 28,
                top: 24,
                bottom: 20,
            })
            .show(&mut card_ui, |ui| {
                self.error_strip(ui, p);
                match &route {
                    Route::Home => {
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let action = home::view(ui, p, &self.manager);
                                if action.rescan {
                                    self.do_rescan(&ctx);
                                }
                                if let Some(id) = action.open_config {
                                    self.open_config(&id);
                                }
                                ui.add_space(24.0);
                                split_row(
                                    ui,
                                    |ui| {
                                        ui.label(
                                            RichText::new("关闭窗口后收起为桌面浮窗")
                                                .size(12.0)
                                                .color(p.subtle),
                                        );
                                    },
                                    |ui| {
                                        ui.label(
                                            RichText::new(
                                                "PeriphHub · 2.4G / 蓝牙 / 有线外设统一管理",
                                            )
                                            .size(12.0)
                                            .color(p.subtle),
                                        );
                                    },
                                );
                            });
                    }
                    Route::Config(id) => self.show_config_page(ui, id, p),
                    Route::Settings => self.settings_page(ui, &ctx, p),
                }
            });

        chrome::resize_handles(ui, card, !maximized);
    }
}

/// 桌面上窗口左上角的持久化坐标：**物理像素**。
///
/// 逻辑点（egui 坐标）的含义取决于保存时那块屏幕的缩放，换到别处再用当前
/// 缩放还原就会整体偏移：100% 屏上保存的 (200, 300) 在 150% 屏上会被当成
/// (300, 450) 物理像素。物理坐标是绝对的，只在送进 egui 的那一刻按当前缩放
/// 换算（见 `to_points`）。
fn to_physical([x, y]: [f32; 2], scale: f32) -> [f32; 2] {
    let scale = scale.max(0.1);
    [x * scale, y * scale]
}

/// 物理像素 → 当前窗口的 egui 坐标。egui 之后会按同一缩放乘回去，落点因此
/// 和保存时是同一个屏幕位置，与中间换过几块不同缩放的屏无关。
fn to_points([x, y]: [f32; 2], scale: f32) -> egui::Pos2 {
    let scale = scale.max(0.1);
    egui::pos2(x / scale, y / scale)
}

/// 物理坐标 (x, y) 处那块显示器的有效缩放。
///
/// 只在创建窗口之前用：`with_position` 收的是逻辑点，窗口又会创建在离这个
/// 点最近的那块屏上，所以必须按**那块屏**的缩放换算。拿不到 DPI 时返回
/// `None`，调用方跳过预置位置，交给 `apply_shell` 摆。
pub fn scale_at_physical(x: f32, y: f32) -> Option<f32> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    // SAFETY: 两个调用都只读系统状态并写调用方提供的两个 u32；坐标是普通值。
    unsafe {
        let monitor = MonitorFromPoint(
            POINT {
                x: x as i32,
                y: y as i32,
            },
            MONITOR_DEFAULTTONEAREST,
        );
        if monitor.is_null() {
            return None;
        }
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) != 0 {
            return None;
        }
    }
    (dpi_x > 0).then_some(dpi_x as f32 / 96.0)
}

/// 把旧版本按 `id|model` 存的基线搬到带实例编号的新键下。
///
/// 返回是否搬运成功。档位数对不上（说明不是同一型号留下的基线）就不搬，
/// 让调用方退回采集当前值，避免把别的型号的档位当成这台设备的初始值。
fn adopt_legacy_baseline(
    map: &mut BTreeMap<String, Vec<u16>>,
    legacy: &str,
    key: &str,
    stages: usize,
) -> bool {
    if legacy == key {
        return false;
    }
    let Some(values) = map.get(legacy).cloned() else {
        return false;
    };
    if values.len() != stages {
        return false;
    }
    map.remove(legacy);
    map.insert(key.to_string(), values);
    true
}

/// 基线与快照是否属于同一台设备实例。
///
/// DPI 值和“是谁的”必须来自同一次读取：接收器换配后、首帧快照到达之前，
/// `DeviceInfo` 里可能还留着上一只鼠标的实例编号。两边都读不到编号的设备
/// （雷柏、不报编号的罗技）按 `id|model` 处理，仍算匹配。
fn baseline_matches(info: &DeviceInfo, snap: &crate::driver::Snapshot) -> bool {
    snap.unit_id == info.unit_id
}

/// 配对鼠标必须已获授权且具有有效实例编号，初始值才可用于恢复。
fn receiver_baseline_ready(info: &DeviceInfo, snap: &crate::driver::Snapshot) -> bool {
    info.writable
        && snap.unit_id.as_ref().is_some_and(|id| !id.is_empty())
        && baseline_matches(info, snap)
}

/// 新绑定接收器不迁移旧只读缓存，避免把另一只同名鼠标的 DPI 当作初始值。
fn dpi_baseline_candidate(
    info: &DeviceInfo,
    snap: &crate::driver::Snapshot,
    receiver_bound: bool,
    stored: &BTreeMap<String, Vec<u16>>,
) -> Option<(String, Option<String>, Vec<u16>)> {
    if !snap.caps.dpi.read || snap.dpi.is_empty() || !baseline_matches(info, snap) {
        return None;
    }
    if receiver_bound && !receiver_baseline_ready(info, snap) {
        return None;
    }
    let key = dpi_baseline_key(info);
    if stored.contains_key(&key) {
        return None;
    }
    let legacy = (!receiver_bound && info.unit_id.is_some())
        .then(|| format!("{}|{}", info.id.0, info.model));
    Some((key, legacy, snap.dpi.clone()))
}

/// 设备基线键：container id 在重插后仍稳定，型号能区分同一接收器下换过的
/// 鼠标，实例编号再区分**同型号**的换配——只看型号时，换一只同型号鼠标
/// 会沿用前一只的初始档位，把它当成自己的出厂值恢复回去。
///
/// 没有实例编号的驱动（雷柏，或固件不报编号的罗技）退回 `id|model`，
/// 与旧版本已保存的基线保持兼容。
fn dpi_baseline_key(info: &DeviceInfo) -> String {
    match info.unit_id.as_deref() {
        Some(unit) if !unit.is_empty() => format!("{}|{}|{}", info.id.0, info.model, unit),
        _ => format!("{}|{}", info.id.0, info.model),
    }
}

/// 窗口所在显示器的工作区（已扣掉任务栏）在 egui 坐标里的矩形（含原点）。
///
/// 不能用整块显示器矩形：任务栏占据的高度仍算在屏幕里，主窗口会偏下、
/// 浮窗贴到底部时会压住任务栏。系统返回的是物理像素，egui 的窗口坐标是
/// 点，按当前缩放换算后和 `monitor_work_areas` 保持同一套坐标。
fn work_area_of(hwnd: isize, scale: f32) -> Option<egui::Rect> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    if hwnd == 0 {
        return None;
    }
    let empty = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        rcMonitor: empty,
        rcWork: empty,
        dwFlags: 0,
    };
    // SAFETY: hwnd 是本进程的窗口；GetMonitorInfoW 只写入调用方提供的
    // MONITORINFO，cbSize 已按结构体实际大小填写。
    let ok = unsafe {
        GetMonitorInfoW(
            MonitorFromWindow(hwnd as *mut core::ffi::c_void, MONITOR_DEFAULTTONEAREST),
            &mut info,
        )
    };
    if ok == 0 {
        return None;
    }
    let rc = info.rcWork;
    let scale = scale.max(0.1);
    Some(egui::Rect::from_min_size(
        egui::pos2(rc.left as f32 / scale, rc.top as f32 / scale),
        vec2(
            (rc.right - rc.left) as f32 / scale,
            (rc.bottom - rc.top) as f32 / scale,
        ),
    ))
}

/// 每块显示器的工作区（已扣掉任务栏），单位与 egui 的窗口坐标一致（点）。
///
/// 不能用虚拟桌面的外接矩形：多屏按 L 形/上下错位排布时，外接矩形里也有
/// 不属于任何显示器的空白区域，窗口停在那里其实看不见也抓不到。
fn monitor_work_areas(scale: f32) -> Vec<egui::Rect> {
    use windows_sys::Win32::Foundation::{BOOL, RECT, TRUE};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };

    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _hdc: HDC,
        _clip: *mut RECT,
        data: isize,
    ) -> BOOL {
        // SAFETY: `data` 由 `EnumDisplayMonitors` 的调用方传入，指向活到枚举
        // 返回之后的 `Vec<RECT>`；`info` 在栈上、先清零并填好 `cbSize`。
        unsafe {
            let out = &mut *(data as *mut Vec<RECT>);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                out.push(info.rcWork);
            }
        }
        TRUE
    }

    let mut physical: Vec<RECT> = Vec::new();
    // SAFETY: 回调只把结果推进调用方提供的 Vec；枚举同步执行，Vec 活到
    // EnumDisplayMonitors 返回之后。
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(collect),
            &mut physical as *mut _ as isize,
        );
    }
    let scale = scale.max(0.1);
    physical
        .into_iter()
        .map(|r| {
            egui::Rect::from_min_max(
                egui::pos2(r.left as f32 / scale, r.top as f32 / scale),
                egui::pos2(r.right as f32 / scale, r.bottom as f32 / scale),
            )
        })
        .collect()
}

/// 标题栏是否还有一段落在某块显示器的可用区域内。
///
/// 按可见标题栏判断，抗锯齿余量不能计入可拖动区域。
fn is_reachable(ctx: &egui::Context, pos: egui::Pos2, size: Vec2) -> bool {
    const GRAB_W: f32 = 120.0;
    // 标题栏至少露出这么多高度才算抓得住；完全移出屏幕不算可达。
    const GRAB_H: f32 = 8.0;

    let areas = monitor_work_areas(ctx.pixels_per_point());
    if areas.is_empty() {
        return true;
    }
    let pad = chrome::WINDOW_PAD;
    let card = egui::Rect::from_min_size(
        pos + vec2(pad, pad),
        vec2((size.x - 2.0 * pad).max(0.0), (size.y - 2.0 * pad).max(0.0)),
    );
    let bar = egui::Rect::from_min_max(
        card.min,
        egui::pos2(card.right(), card.top() + chrome::BAR_H.min(card.height())),
    );
    areas.iter().any(|area| {
        let hit = bar.intersect(*area);
        hit.width() >= GRAB_W && hit.height() >= GRAB_H
    })
}

/// 初始化无边框外壳：关闭系统缝线，圆角由界面绘制，阴影独立向窗外扩展。
fn window_shell(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    if let Some(window) = cc.winit_window() {
        use winit::platform::windows::WindowExtWindows;
        // 始终关掉：它的 DWM 投影必须留 1px 非客户区，那 1px 是一条
        // 按窗口改不掉颜色的缝线，投影交给独立分层窗口。
        window.set_undecorated_shadow(false);
    }

    let Ok(handle) = cc.window_handle() else {
        return None;
    };
    let RawWindowHandle::Win32(win) = handle.as_raw() else {
        return None;
    };
    let hwnd = win.hwnd.get() as *mut core::ffi::c_void;
    let set = |attr: u32, value: u32| {
        // SAFETY: `hwnd` came from winit for this very window and the value
        // outlives the call; DWM only reads `size` bytes from it.
        unsafe {
            windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                hwnd,
                attr,
                &value as *const u32 as *const core::ffi::c_void,
                std::mem::size_of::<u32>() as u32,
            )
        }
    };
    // Win11（build >= 22000）：透明窗口仍会被 DWM 补一圈 1px 边框，关掉它，
    // 卡片的轮廓只由自绘的圆角和描边决定。Win10 拒绝该属性，无需处理。
    // DWM 圆角不支持逐像素透明窗口，继续使用界面自绘的抗锯齿轮廓。
    if is_win11() {
        set(
            windows_sys::Win32::Graphics::Dwm::DWMWA_BORDER_COLOR as u32,
            windows_sys::Win32::Graphics::Dwm::DWMWA_COLOR_NONE,
        );
    }
    install_window_hooks(hwnd);
    // 投影没法画在主窗口里：窗口会被裁成卡片形状才能让边距上的点击穿透到
    // 桌面和其他应用（见 `crate::shadow` 的模块注释），裁剪同样裁掉绘制。
    crate::shadow::attach(hwnd);
    Some(win.hwnd.get())
}

// ---- 卡片形状：区域决定命中测试，影子另开一个窗口 -----------------------------

/// 原窗口过程：`SetWindowLongPtrW` 换下来后，其余消息原样转发给它。
static ORIGINAL_WNDPROC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// 可见卡片到窗口边缘的抗锯齿余量（物理像素，f32 位模式）。
static CARD_INSET: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// 卡片圆角（物理像素，f32 位模式）。
static CARD_RADIUS_PX: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 接管窗口过程，只为在几何变化时立刻同步"卡片区域 + 投影窗口"。
///
/// 拖动和缩放走的是系统模态循环，界面那侧不会再有帧：区域的裁剪框和投影
/// 窗口的位置只能在这里跟。其余消息原样转发给 winit 的过程。
fn install_window_hooks(hwnd: windows_sys::Win32::Foundation::HWND) {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, GWLP_WNDPROC,
    };

    if ORIGINAL_WNDPROC.load(Ordering::Relaxed) != 0 {
        return;
    }
    // SAFETY: hwnd 是本进程的窗口，窗口过程在本进程内；换下来的过程指针
    // 只用于转发消息，生命周期到窗口销毁为止。
    unsafe {
        let old = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
        if old == 0 {
            return;
        }
        ORIGINAL_WNDPROC.store(old, Ordering::Relaxed);
        let proc: unsafe extern "system" fn(
            windows_sys::Win32::Foundation::HWND,
            u32,
            windows_sys::Win32::Foundation::WPARAM,
            windows_sys::Win32::Foundation::LPARAM,
        ) -> windows_sys::Win32::Foundation::LRESULT = window_hook;
        SetWindowLongPtrW(hwnd, GWLP_WNDPROC, proc as usize as isize);
    }
}

/// 几何一变（移动、缩放、改 z 序）就重新对齐区域与投影。
unsafe extern "system" fn window_hook(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, WM_MOVE, WM_SIZE, WM_WINDOWPOSCHANGED, WNDPROC,
    };

    // 这些消息本身就是"矩形/尺寸/z 序变了"，处理完再转发，winit 那边拿到的
    // 仍是同一条消息（这里只读状态，不改参数）。
    if matches!(msg, WM_WINDOWPOSCHANGED | WM_MOVE | WM_SIZE) {
        crate::shadow::follow_geometry(hwnd);
        apply_card_region(hwnd);
    }

    let old = ORIGINAL_WNDPROC.load(std::sync::atomic::Ordering::Relaxed);
    if old == 0 {
        return 0;
    }
    // SAFETY: `old` 是本模块通过 `SetWindowLongPtrW` 保存的原始窗口过程地址，
    // 非零即有效；参数由系统原样传入，这里只做转发。
    unsafe {
        let old_proc: WNDPROC = std::mem::transmute(old);
        CallWindowProcW(old_proc, hwnd, msg, wparam, lparam)
    }
}

/// 区域比可见卡片向外扩的物理像素：egui 的边缘羽化占 1px，取整最多再偏
/// 0.5px，留 2px 才能保证边界一定落在卡片之外。
const REGION_BLEED: f32 = 2.0;

/// 窗口区域参数：`(到窗口边缘的 inset, 圆角半径)`，单位物理像素。
///
/// 四边向外放宽，圆角随实际放宽量增加；向下取整避免二值掩码切入羽化。
/// 余量较小时区域可以贴到窗口边缘，仍需保留圆角；最大化返回 `None`。
fn region_geometry(card_inset: f32, card_radius: f32) -> Option<(i32, i32)> {
    if card_radius <= 0.0 {
        return None;
    }
    let inset = (card_inset - REGION_BLEED).max(0.0).floor() as i32;
    let radius = (card_radius + card_inset - inset as f32).max(0.0).floor() as i32;
    Some((inset, radius))
}

/// 把主窗口裁成卡片形状（比可见卡片向外扩 `REGION_BLEED`）：区域之外的像素
/// 不属于这个窗口，点击直接落到下面的桌面或其他应用。
///
/// 二值区域必须包住界面的羽化轮廓；阴影失败也保持区域，避免透明角挡住点击。
/// 只有尺寸或轮廓变化时真正设置区域。
fn apply_card_region(hwnd: windows_sys::Win32::Foundation::HWND) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, CreateRoundRectRgn, SetWindowRgn};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect, IsZoomed};

    /// 上一次设过的区域参数。
    type RegionKey = (i32, i32, i32, i32, i32, i32);
    static LAST: Mutex<Option<RegionKey>> = Mutex::new(None);
    /// 是否已经设过区域。复位只需要发一次，每帧都发会一直触发重绘。
    static CLIPPED: AtomicBool = AtomicBool::new(false);

    let card_inset = f32::from_bits(CARD_INSET.load(Ordering::Relaxed));
    let card_radius = f32::from_bits(CARD_RADIUS_PX.load(Ordering::Relaxed));
    // 系统缩放处于模态循环时还没有新一帧，直接读取最大化状态。
    // SAFETY: `hwnd` 是本进程的主窗口句柄，`IsZoomed` 只读窗口状态，不转移所有权。
    let geometry = if unsafe { IsZoomed(hwnd) } != 0 {
        None
    } else {
        region_geometry(card_inset, card_radius)
    };
    let (inset, radius) = geometry.unwrap_or((0, 0));

    let mut client = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: 三个都是本窗口的纯查询，结构体在栈上。
    unsafe {
        if GetClientRect(hwnd, &mut client) == 0 {
            return;
        }
    }
    let (cw, ch) = (client.right, client.bottom);
    if cw <= 0 || ch <= 0 {
        return;
    }
    // 区域用的是**窗口**坐标，客户区可能不在 (0,0)（最大化时尤其如此）。
    let mut origin = POINT { x: 0, y: 0 };
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `hwnd` 是本窗口的有效句柄；两个调用只把结果写入栈上的 `origin` 和
    // `frame`，结构体在调用期间存活且类型与 API 匹配。
    unsafe {
        if ClientToScreen(hwnd, &mut origin) == 0 || GetWindowRect(hwnd, &mut frame) == 0 {
            return;
        }
    }
    let (dx, dy) = (origin.x - frame.left, origin.y - frame.top);
    let key = (cw, ch, inset, radius, dx, dy);

    // 锁中毒时继续用里面的值：这里只是缓存，不能因为一次 panic 就永久
    // 停止更新区域（那会让透明边距重新变成点击挡板）。
    let mut last = match LAST.lock() {
        Ok(last) => last,
        Err(poisoned) => poisoned.into_inner(),
    };
    if *last == Some(key) {
        return;
    }
    // 先记下“尝试过”再释放锁：`SetWindowRgn` 会同步派发窗口消息，子类化
    // 的窗口过程可能重入本函数；持锁调用会死锁。
    *last = Some(key);
    drop(last);

    let mut ok = true;
    // SAFETY: 区域归系统所有（成功设置后由系统释放），不在这里删。
    unsafe {
        if geometry.is_none() && CLIPPED.swap(false, Ordering::Relaxed) {
            if SetWindowRgn(hwnd, std::ptr::null_mut(), 1) == 0 {
                // 区域还在：保留 CLIPPED，下一帧重新尝试移除。
                CLIPPED.store(true, Ordering::Relaxed);
                ok = false;
            }
        } else if geometry.is_some() {
            // 区域是客户区往里收 `inset` 后的圆角矩形（卡片本体外扩一圈）；
            // GDI 圆角区域的右/下端点会再少一列，补 1 才能保持四边对称。
            let rgn = CreateRoundRectRgn(
                dx + inset,
                dy + inset,
                dx + cw - inset + 1,
                dy + ch - inset + 1,
                radius * 2,
                radius * 2,
            );
            if rgn.is_null() {
                ok = false;
            } else if SetWindowRgn(hwnd, rgn, 1) == 0 {
                // 设置失败时区域仍归调用方，删掉以免泄漏。
                windows_sys::Win32::Graphics::Gdi::DeleteObject(rgn);
                ok = false;
            } else {
                CLIPPED.store(true, Ordering::Relaxed);
            }
        }
    }
    if !ok {
        // 失败不缓存：下一帧继续重试，直到系统恢复。
        let mut last = match LAST.lock() {
            Ok(last) => last,
            Err(poisoned) => poisoned.into_inner(),
        };
        if *last == Some(key) {
            *last = None;
        }
    }
}

/// CurrentBuildNumber >= 22000 即 Win11；读不到时按 Win11 处理——那些
/// DWMWA 属性在不支持的系统上只是被静默拒绝，没有副作用。
fn is_win11() -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};

    let sub: Vec<u16> = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let name: Vec<u16> = "CurrentBuildNumber"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut buf = [0u16; 16];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: sub/name 是带 NUL 结尾的宽字符串且在调用期间存活；`buf` 是栈上
    // 有效缓冲区，`size` 传入它的字节容量，系统不会写出超过该长度的数据。
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            &mut size,
        )
    };
    if rc != 0 {
        return true;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
        .trim()
        .parse::<u32>()
        .map(|build| build >= 22000)
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 错误浮层先保持 5 秒，再用 1 秒线性淡出；周期走完后返回 None，
    /// 否则同一轮提示会在每帧重新出现。
    #[test]
    fn toast_holds_then_fades_out() {
        assert_eq!(toast_alpha(Duration::ZERO), Some(1.0));
        assert_eq!(
            toast_alpha(ERR_TOAST_HOLD - Duration::from_millis(1)),
            Some(1.0)
        );
        assert_eq!(toast_alpha(ERR_TOAST_HOLD), Some(1.0));
        let half =
            toast_alpha(ERR_TOAST_HOLD + Duration::from_millis(500)).expect("淡出中途仍在展示");
        assert!((half - 0.5).abs() < 1e-6, "淡出一半应为半透明，实际 {half}");
        assert_eq!(
            toast_alpha(ERR_TOAST_HOLD + ERR_TOAST_FADE),
            None,
            "正好走完周期就结束，不能卡在 alpha=0 继续占着浮层"
        );
        assert_eq!(
            toast_alpha(Duration::from_secs(30)),
            None,
            "同一条错误挂很久也不能重新冒出来"
        );
    }

    /// 同一条错误每帧都出现时沿用原计时；换一条错误、或用户重新操作清掉
    /// 提示后才重新起算。
    #[test]
    fn toast_restarts_only_for_a_new_message() {
        assert!(toast_needs_restart(None, "写入失败"));
        assert!(!toast_needs_restart(Some("写入失败"), "写入失败"));
        assert!(toast_needs_restart(Some("写入失败"), "设备无响应"));
    }

    /// 区域边界必须落在卡片外面至少 1px：正好压在卡片上时，egui 那 1px 羽化
    /// 会被单色掩码啃掉，圆角就露出一排台阶（beta.3 之前的实际症状）。常见
    /// 缩放都要成立，非整数倍率是取整误差最大的地方。
    #[test]
    fn region_clears_the_card_edge_at_every_scale() {
        for scale in [0.75f32, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 3.0] {
            let card_inset = chrome::WINDOW_PAD * scale;
            let card_radius = chrome::WINDOW_RADIUS as f32 * scale;
            let (inset, radius) = region_geometry(card_inset, card_radius)
                .unwrap_or_else(|| panic!("scale={scale} 应当有区域"));
            let bleed = card_inset - inset as f32;
            assert!(
                bleed >= 1.0,
                "scale={scale} 区域只外扩 {bleed}px，羽化仍会被切"
            );
            // 外扩多少，半径就得加多少：两者不同步时区域是另一条弧，角上会
            // 反过来切进卡片。
            let radius_bleed = radius as f32 - card_radius;
            assert!(
                (radius_bleed - bleed).abs() <= 1.0,
                "scale={scale} 半径多出 {radius_bleed}px，位移却是 {bleed}px"
            );
        }
    }

    /// 最大化时窗口就是整块卡片：不裁区域，边距上的点击不必再让给桌面。
    #[test]
    fn maximized_windows_are_not_clipped() {
        assert!(region_geometry(0.0, 0.0).is_none());
    }

    fn info(unit_id: Option<&str>) -> DeviceInfo {
        DeviceInfo {
            id: DeviceId(Arc::from("hid\\vid_046d&pid_c53f")),
            brand: "Logitech".into(),
            model: "G304 Lightspeed Wireless Gaming Mouse".into(),
            unit_id: unit_id.map(str::to_string),
            kind: crate::driver::DeviceType::Mouse,
            connection: crate::hid::ConnectionType::Wireless24G,
            has_config: true,
            writable: true,
            policy_writable: true,
            evidence: None,
            limits: crate::driver::Limits::default(),
            reason: None,
        }
    }

    /// 同一接收器换配**同型号**鼠标时，container id 和型号都不变，只有实例
    /// 编号变。基线键必须跟着实例走，否则新鼠标的“恢复初始值”会用上一只
    /// 的档位。
    #[test]
    fn baseline_key_follows_the_device_instance() {
        let first = dpi_baseline_key(&info(Some("3412A70C")));
        let second = dpi_baseline_key(&info(Some("AABBCCDD")));
        assert_ne!(first, second, "换配后必须换基线键");
        assert_eq!(
            first,
            dpi_baseline_key(&info(Some("3412A70C"))),
            "同一实例的键必须稳定，重插后才能找回自己的基线"
        );
        // 读不到实例编号的驱动退回旧键，旧版本保存的基线继续有效。
        assert_eq!(
            dpi_baseline_key(&info(None)),
            "hid\\vid_046d&pid_c53f|G304 Lightspeed Wireless Gaming Mouse"
        );
    }

    /// 升级路径：旧版本按 `id|model` 存基线，读到实例编号后键变三段。旧值
    /// 必须搬到新键下，否则会被当成“没有基线”重新采集当前（可能已被用户改过
    /// 的）档位，“恢复初始值”就失效了。
    #[test]
    fn legacy_baseline_is_adopted_instead_of_recaptured() {
        let mut map: BTreeMap<String, Vec<u16>> = BTreeMap::new();
        map.insert("hid|G304".into(), vec![400, 800, 1600, 3200, 6400]);
        let key = "hid|G304|3412A70C";

        assert!(adopt_legacy_baseline(&mut map, "hid|G304", key, 5));
        assert_eq!(map.get(key), Some(&vec![400, 800, 1600, 3200, 6400]));
        assert!(!map.contains_key("hid|G304"), "旧键要删掉，不能继续串值");

        // 已经搬过一次：没有旧值可搬，交给调用方采集当前值。
        assert!(!adopt_legacy_baseline(&mut map, "hid|G304", key, 5));

        // 键相同（没有实例编号的设备）不需要搬。
        assert!(!adopt_legacy_baseline(&mut map, "hid|G502", "hid|G502", 5));

        // 档位数对不上：不是同一型号的基线，宁可不搬。
        map.insert("hid2|G304".into(), vec![400, 800]);
        assert!(!adopt_legacy_baseline(
            &mut map,
            "hid2|G304",
            "hid2|G304|AAAA",
            5
        ));
        assert!(map.contains_key("hid2|G304"), "搬不动时旧键要留着");
    }

    /// 基线与快照必须属于同一实例：换配后、首帧快照到达之前，身份对不上
    /// 就不该拿旧基线去配新设备的 DPI。
    #[test]
    fn baseline_requires_the_snapshot_to_match_the_identity() {
        let mut snap = crate::driver::Snapshot::default();
        let device = info(Some("3412A70C"));

        snap.unit_id = Some("AABBCCDD".into());
        assert!(!baseline_matches(&device, &snap), "换了实例不能沿用基线");

        snap.unit_id = Some("3412A70C".into());
        assert!(baseline_matches(&device, &snap));

        // 两边都读不到编号：按 container + 型号 处理，旧路径仍然成立。
        let no_id = info(None);
        snap.unit_id = None;
        assert!(baseline_matches(&no_id, &snap));
        // 一边有、一边没有同样不算同一实例。
        snap.unit_id = Some("3412A70C".into());
        assert!(!baseline_matches(&no_id, &snap));
    }

    /// 旧只读接收器缓存可能属于另一只同名鼠标，不能成为新实例的恢复目标。
    #[test]
    fn bound_receiver_uses_current_instance_instead_of_legacy_cache() {
        let mut device = info(Some("AABBCCDD"));
        device.model = "G Pro Wireless".into();
        let legacy = format!("{}|{}", device.id.0, device.model);
        let mut stored = BTreeMap::from([(legacy.clone(), vec![800])]);
        let snap = crate::driver::Snapshot {
            unit_id: device.unit_id.clone(),
            caps: crate::driver::Caps::MOUSE_DPI,
            dpi: vec![1600],
            ..Default::default()
        };
        let (key, migration, values) =
            dpi_baseline_candidate(&device, &snap, true, &stored).expect("新实例的初始值");
        assert!(migration.is_none());
        stored.insert(key.clone(), values);
        assert_eq!(stored[&key], [1600]);
        assert_eq!(stored[&legacy], [800], "保留旧数据，不迁移到新鼠标");
    }

    /// 只读或实例编号缺失时不采集，避免之后授权时带入不可靠的恢复值。
    #[test]
    fn bound_receiver_baseline_requires_authorized_instance() {
        let mut device = info(Some("AABBCCDD"));
        let mut snap = crate::driver::Snapshot {
            unit_id: device.unit_id.clone(),
            caps: crate::driver::Caps::MOUSE_DPI,
            dpi: vec![1600],
            ..Default::default()
        };
        let stored = BTreeMap::new();
        device.writable = false;
        assert!(dpi_baseline_candidate(&device, &snap, true, &stored).is_none());
        device.writable = true;
        for unit_id in [None, Some(String::new())] {
            device.unit_id = unit_id.clone();
            snap.unit_id = unit_id;
            assert!(dpi_baseline_candidate(&device, &snap, true, &stored).is_none());
            assert!(!receiver_baseline_ready(&device, &snap));
        }
    }

    /// 原有 G304 升级路径仍保留旧初始值，不受新接收器规则影响。
    #[test]
    fn unbound_driver_keeps_legacy_baseline_migration() {
        let device = info(Some("AABBCCDD"));
        let legacy = format!("{}|{}", device.id.0, device.model);
        let stored = BTreeMap::from([(legacy.clone(), vec![800])]);
        let snap = crate::driver::Snapshot {
            unit_id: device.unit_id.clone(),
            caps: crate::driver::Caps::MOUSE_DPI,
            dpi: vec![1600],
            ..Default::default()
        };
        let (_, migration, _) =
            dpi_baseline_candidate(&device, &snap, false, &stored).expect("原有升级路径");
        assert_eq!(migration, Some(legacy));
    }

    /// 100% 屏保存、换到任意缩放的屏上恢复：落回去的物理位置必须一样。
    /// 旧实现存逻辑点、用当前缩放还原，150% 屏上会整体偏移 1.5 倍。
    #[test]
    fn restored_position_does_not_drift_across_scales() {
        let saved = to_physical([200.0, 300.0], 1.0);
        for scale in [1.0f32, 1.1, 1.25, 1.5, 1.75, 2.0] {
            let points = to_points(saved, scale);
            // egui 把点交给 winit 前会按当前缩放乘回去。
            assert!(
                (points.x * scale - saved[0]).abs() < 0.01
                    && (points.y * scale - saved[1]).abs() < 0.01,
                "scale={scale} 恢复后落点漂到了 ({}, {})",
                points.x * scale,
                points.y * scale
            );
        }
    }

    /// 同一块屏上保存再恢复必须原地：换算本身不能引入偏移（含负坐标的
    /// 副屏，窗口放在主屏左侧时为负）。
    #[test]
    fn position_round_trips_on_the_same_screen() {
        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            for start in [[200.0f32, 300.0], [-1288.0, -40.0]] {
                let back = to_points(to_physical(start, scale), scale);
                assert!((back.x - start[0]).abs() < 0.01, "scale={scale}");
                assert!((back.y - start[1]).abs() < 0.01, "scale={scale}");
            }
        }
    }
}
