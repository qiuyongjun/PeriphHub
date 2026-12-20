use std::time::Instant;

use eframe::egui::{
    self, Align, CornerRadius, Layout, Margin, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use crate::devices::{DeviceId, DeviceManager, Entry, Link};
use crate::driver::{self, DeviceProfile, Verification};
use crate::theme::{
    alpha, battery_color, battery_level, battery_text, brand_badge, card_shadow, heading, meta,
    numeral, text, Palette,
};
use crate::ui::widgets::{
    action_link, activated, connection_chip_colored, connection_color, device_tile, focus_ring,
    hairline, metric_col, mix, pill, primary_button, refresh_button, short_model, skeleton,
    split_row, status_dot, surface, vrule, CARD_RADIUS, RESCAN_HINT,
};

/// Height of a device card's body block; every variant pads to it so cards in
/// the same row keep their feet on one line.
///
/// 指标是"标签 + 数值"两行（约 45）；只读卡片是标题加最多两行说明（约 49）。
/// 槽位按更高的一方收：两个变体都装得下，谁也不会把同排的卡片挤得不齐。
const BODY_H: f32 = 50.0;
/// Inner content height of every device card: header + body + rule + footer.
const CARD_H: f32 = 158.0;
/// Card inner margin. 点击区高度和 Frame 边距必须来自同一个值。
const CARD_PAD: i8 = 16;
/// Side of the letter tile in card headers. The title block must reserve the
/// same height, or egui centers a zero-height rect on the row's midline and
/// the two text lines hang below the tile (they did: ~14px too low).
const TILE: f32 = 38.0;

#[derive(Default)]
pub struct HomeAction {
    pub open_config: Option<DeviceId>,
    pub rescan: bool,
}

/// 扫描完成/失败后短时间展示结果反馈；与浮窗共用同一节奏。
const SCAN_NOTICE_SECS: u64 = 2;

/// 未验证型号的标记文案：卡片和配置页用同一个词，避免同一种状态两种说法。
const UNVERIFIED_BADGE: &str = "未验证";
const UPSTREAM_BADGE: &str = "上游适配";

/// 工作台概览与自适应设备网格，保留现有状态排序和页面入口。
pub fn view(ui: &mut Ui, p: &Palette, manager: &DeviceManager) -> HomeAction {
    ui.spacing_mut().item_spacing.y = 0.0;
    let mut action = HomeAction::default();
    let entries = manager.list();
    let total = entries.len();
    let online = entries
        .iter()
        .filter(|e| matches!(e.state.link, Link::Online))
        .count();
    let connecting = entries
        .iter()
        .filter(|e| matches!(e.state.link, Link::Connecting))
        .count();
    let scanning = manager.is_scanning();
    let completed = manager.last_scan_completed();
    let failed = manager.last_scan_failed();
    let recently_scanned = completed
        .is_some_and(|c| failed.is_none_or(|f| c > f) && c.elapsed().as_secs() < SCAN_NOTICE_SECS);

    header(ui, p, &mut action, recently_scanned, scanning);
    ui.add_space(14.0);
    overview(
        ui,
        p,
        total,
        online,
        connecting,
        completed,
        failed,
        manager.auto_detect_enabled(),
        scanning,
    );
    ui.add_space(16.0);

    split_row(
        ui,
        |ui| {
            if !entries.is_empty() {
                ui.label(meta("点击卡片进入配置", p.dim));
            }
        },
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(heading("我的设备", text::SUBTITLE, p.text));
            if manager.is_demo() {
                pill(ui, p, "演示数据", p.info);
            }
        },
    );
    ui.add_space(10.0);

    if entries.is_empty() {
        empty_state(ui, p, &mut action, manager.is_scanning());
        return action;
    }

    let gap = 14.0;
    // 三列只在宽窗口启用，确保长型号和回报率在常用尺寸下完整可读。
    let min_w = 340.0;
    let avail = ui.available_width();
    let cols = (((avail + gap) / (min_w + gap)).floor() as usize).clamp(1, 3);
    let card_w = (avail - gap * (cols.saturating_sub(1)) as f32) / cols as f32;

    // Offline devices drop to the end: what still works should be read first.
    let mut order: Vec<&Entry> = entries.iter().collect();
    order.sort_by_key(|e| matches!(e.state.link, Link::Offline(_)) as u8);

    // 行距只加在行与行之间：最后一行后面那一截空行会把页脚推到窗口外，
    // 而它本身不承担任何分隔作用。
    for (row_index, row) in order.chunks(cols).enumerate() {
        if row_index > 0 {
            ui.add_space(gap);
        }
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (i, entry) in row.iter().enumerate() {
                if i > 0 {
                    ui.add_space(gap);
                }
                ui.allocate_ui_with_layout(
                    Vec2::new(card_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(card_w);
                        if device_card(ui, p, entry) {
                            action.open_config = Some(entry.info.id.clone());
                        }
                    },
                );
            }
        });
    }
    action
}

/// 页首只保留页面身份与唯一的检测动作，让设备内容尽早上屏。
fn header(
    ui: &mut Ui,
    p: &Palette,
    action: &mut HomeAction,
    recently_scanned: bool,
    scanning: bool,
) {
    split_row(
        ui,
        |ui| {
            let label = if scanning {
                "正在扫描…"
            } else if recently_scanned {
                "已更新"
            } else {
                "重新扫描"
            };
            ui.add_enabled_ui(!scanning, |ui| {
                if refresh_button(
                    ui,
                    p,
                    label,
                    &format!("重新检测已连接的外设（{RESCAN_HINT}）"),
                ) {
                    action.rescan = true;
                }
            });
        },
        |ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(heading("设备工作台", text::TITLE, p.text));
                ui.add_space(5.0);
                ui.label(meta("连接状态一目了然，设备配置触手可及", p.dim));
            });
        },
    );
}

/// 用一条紧凑概览替代重复的大数字区块，同时呈现扫描、失败与连接过程。
#[allow(clippy::too_many_arguments)]
fn overview(
    ui: &mut Ui,
    p: &Palette,
    total: usize,
    online: usize,
    connecting: usize,
    completed: Option<Instant>,
    failed: Option<Instant>,
    auto_detect: bool,
    scanning: bool,
) {
    surface(ui, p, Margin::symmetric(16, 11), |ui| {
        split_row(
            ui,
            |ui| {
                // 失败状态悬到下一次成功扫描，状态点不能 2 秒后自己变绿。
                let failed_recent = failed.is_some_and(|f| completed.is_none_or(|c| f > c));
                // 状态点代表“整条检测链路是否可信”：自动检测不可用、扫描失败、
                // 插拔合并中或设备连接中都算需要留意；全部离线不是正常态。
                let color = if scanning || connecting > 0 || failed_recent || !auto_detect {
                    p.warn
                } else if total == 0 {
                    p.dim
                } else if online == 0 {
                    p.danger
                } else {
                    p.ok
                };
                // 这个槽位在 split_row 里按从右往左排，先加的文字落在最右，
                // 再加状态点就回到文字左侧——和设备卡里"点在左、文字在右"一致。
                ui.label(meta(
                    sync_text(completed, failed, auto_detect, scanning),
                    p.dim,
                ));
                ui.add_space(2.0);
                status_dot(ui, color, scanning);
            },
            |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    ui.label(numeral(total.to_string(), text::HEADING, p.text));
                    ui.label(meta("台设备", p.dim));
                    ui.add_space(13.0);
                    ui.label(numeral(
                        online.to_string(),
                        text::HEADING,
                        if online > 0 { p.ok } else { p.dim },
                    ));
                    ui.label(meta("台在线", p.dim));
                    if connecting > 0 {
                        ui.add_space(7.0);
                        pill(ui, p, &format!("{connecting} 连接中"), p.warn);
                    }
                });
            },
        );
    });
}

/// 空态区分扫描中与扫描结束，并保留真实支持范围。
fn empty_state(ui: &mut Ui, p: &Palette, action: &mut HomeAction, scanning: bool) {
    surface(ui, p, Margin::same(24), |ui| {
        ui.set_width(ui.available_width());
        ui.vertical_centered(|ui| {
            ui.add_space(32.0);
            brand_badge(ui, 48.0, p);
            ui.add_space(16.0);
            // 首次扫描在后台跑：这期间说"还没有检测到设备"是错的，
            // 用户会以为设备没被认出来。
            let (title, note) = if scanning {
                ("正在扫描设备…", "正在检测 USB 与蓝牙上的外设，请稍候")
            } else {
                (
                    "还没有检测到设备",
                    "请连接设备、接收器或 USB 数据线，然后重新扫描",
                )
            };
            ui.label(heading(title, text::HEADING, p.text));
            ui.add_space(7.0);
            ui.label(RichText::new(note).size(12.0).color(p.dim));
            if !scanning {
                ui.add_space(4.0);
                // 诚实说明支持范围：未知 VID/PID 的设备在 enumerate 里被整个
                // 过滤掉了，用户手里的鼠标不在支持列表时，看到"未发现设备"
                // 最容易得出的结论是程序坏了，而不是型号不支持。文案从设备
                // 总表生成（见 supported_summary），新增型号不会漏改这里。
                ui.label(RichText::new(supported_summary()).size(12.0).color(p.dim));
                ui.add_space(20.0);
                if primary_button(
                    ui,
                    p,
                    "扫描设备",
                    &format!("重新检测已连接的外设（{RESCAN_HINT}）"),
                ) {
                    action.rescan = true;
                }
            }
            ui.add_space(28.0);
        });
    });
}

/// 统一身份、指标与动作区；离线表面降低明度，悬停只增强边界。
fn device_card(ui: &mut Ui, p: &Palette, entry: &Entry) -> bool {
    let offline = matches!(entry.state.link, Link::Offline(_));
    let connecting = matches!(entry.state.link, Link::Connecting);
    let tint = connection_color(p, entry.info.connection);

    // Offline devices sink back into the background instead of looking
    // just as alive as connected ones.
    let card_fill = if offline {
        mix(p.card, p.bg, 0.55)
    } else {
        p.card
    };
    let text_col = if offline { p.dim } else { p.text };

    let card_id = ui
        .scope_id()
        .with(("device-card", entry.info.id.0.as_ref()));
    // 整卡点击区必须在子控件之前注册：egui 命中测试取最后注册的重叠控件，
    // 放在后面会盖住内部 Label 的悬浮提示和页脚链接的悬停反馈。
    let card_rect = egui::Rect::from_min_size(
        ui.cursor().min,
        Vec2::new(ui.available_width(), CARD_H + CARD_PAD as f32 * 2.0),
    );
    let response = ui.interact(card_rect, card_id, Sense::click());
    let mut clicked_button = false;
    let frame = egui::Frame::new()
        .fill(card_fill)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::same(CARD_PAD))
        .shadow(card_shadow(p))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let card_top = ui.cursor().top();

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let letter = entry
                    .info
                    .brand
                    .chars()
                    .next()
                    .map(|c| c.to_uppercase().to_string())
                    .unwrap_or_else(|| "P".into());
                device_tile(ui, p, entry.info.kind, &letter, tint, TILE);
                ui.add_space(10.0);
                // The link chip is laid out after this block, so its width has
                // to be reserved up front: otherwise a long product name eats
                // the row and the chip slides out of the card.
                // 适配来源标记也预留宽度，避免被连接方式 chip 挤出卡片。
                let badge = if entry.info.has_config
                    && entry.info.policy_writable
                    && entry.info.evidence == Some(Verification::Imported)
                {
                    Some(UPSTREAM_BADGE)
                } else if entry.info.has_config && !entry.info.policy_writable {
                    Some(UNVERIFIED_BADGE)
                } else {
                    None
                };
                let badge_w = if let Some(badge) = badge {
                    ui.painter()
                        .layout_no_wrap(
                            badge.to_owned(),
                            egui::FontId::proportional(text::MICRO),
                            p.warn,
                        )
                        .size()
                        .x
                        + 8.0
                } else {
                    0.0
                };
                let chip_w = ui
                    .painter()
                    .layout_no_wrap(
                        entry.info.connection.label().to_owned(),
                        egui::FontId::proportional(text::MICRO),
                        tint,
                    )
                    .size()
                    .x
                    + 18.0
                    + badge_w;
                let title_w = (ui.available_width() - chip_w - 10.0).max(60.0);
                ui.allocate_ui_with_layout(
                    // Height must match the tile: with 0 egui centers an empty
                    // rect on the row's midline and the text hangs below it.
                    Vec2::new(title_w, TILE),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(title_w);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        // 型号在上、厂家在下：用户先认“哪台设备”，厂牌是补充
                        // 信息，字号与字重也按这个层级收（见 config 页同一顺序）。
                        let full = entry.info.model.as_str();
                        let title = short_model(full);
                        let label = ui.add(
                            // 自动的“省略时提示”会和下面手写的完整型号提示叠成
                            // 两条 tooltip，与配置页保持同一处理。
                            egui::Label::new(heading(title, text::SUBTITLE, text_col))
                                .truncate()
                                .show_tooltip_when_elided(false),
                        );
                        // The shortened title is a convenience; the device's
                        // own name stays one hover away.
                        if title != full {
                            label.on_hover_text(full);
                        }
                        ui.add(
                            egui::Label::new(
                                RichText::new(entry.info.brand.to_uppercase())
                                    .size(11.0)
                                    .extra_letter_spacing(0.7)
                                    .color(p.subtle),
                            )
                            .truncate(),
                        );
                    },
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let chip_color = if offline { p.dim } else { tint };
                    connection_chip_colored(ui, p, entry.info.connection, chip_color);
                    if let Some(badge) = badge {
                        ui.add_space(4.0);
                        let label = ui.label(RichText::new(badge).size(text::MICRO).color(p.warn));
                        if badge == UPSTREAM_BADGE {
                            label.on_hover_text("本项目未实测；只改运行态，不承诺断电保存");
                        }
                    }
                });
            });
            ui.add_space(11.0);
            hairline(ui, p, 165);
            ui.add_space(11.0);

            let body_top = ui.cursor().top();
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), BODY_H),
                Layout::top_down(Align::Min),
                |ui| {
                    if !entry.info.has_config {
                        read_only_body(ui, p, entry.info.reason);
                    } else if entry.state.snap.is_some() {
                        metrics(ui, p, entry);
                    } else if entry.state.sync.stale {
                        failed_body(ui, p);
                    } else {
                        loading_body(ui, p);
                    }
                },
            );
            // Every body variant reserves the same slot, so a read-only card
            // still lines its footer up with the configurable card beside it.
            let used = ui.cursor().top() - body_top;
            if used < BODY_H {
                ui.add_space(BODY_H - used);
            }

            ui.add_space(11.0);
            hairline(ui, p, 165);
            ui.add_space(7.0);

            // 页脚只有一条动作链接和一枚状态点，用 26px 行高就够；默认的
            // interact_size 会把整行撑到 32，白白多占一截卡片高度。
            ui.spacing_mut().interact_size.y = 26.0;
            split_row(
                ui,
                |ui| {
                    let label = if !entry.info.has_config {
                        "查看详情"
                    } else if offline {
                        "查看离线原因"
                    } else if connecting {
                        "查看状态"
                    } else if !entry.info.writable {
                        "查看参数"
                    } else {
                        "设备配置"
                    };
                    if action_link(ui, p, label, offline).clicked() {
                        clicked_button = true;
                    }
                },
                |ui| {
                    let (text, status_color) = match &entry.state.link {
                        Link::Offline(_) => ("设备离线", p.danger),
                        Link::Connecting => ("正在连接", p.warn),
                        Link::Online if entry.state.sync.stale => ("同步异常", p.warn),
                        Link::Online if entry.state.pending_confirm => ("等待设备确认", p.warn),
                        Link::Online => match entry.state.synced {
                            Some(t) if t.elapsed().as_secs() < 2 => ("刚刚同步", p.ok),
                            Some(_) => ("设备在线", p.ok),
                            None => ("设备已连接", p.ok),
                        },
                    };
                    status_dot(ui, status_color, connecting);
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(text)
                            .size(12.0)
                            .color(if offline || connecting {
                                status_color
                            } else {
                                p.dim
                            }),
                    );
                },
            );
            // Pad to a fixed content height so every card in a row ends on the
            // same line, whatever variant its body rendered.
            let used = ui.cursor().top() - card_top;
            if used < CARD_H {
                ui.add_space(CARD_H - used);
            }
        });

    let rect = frame.response.rect;
    let t =
        ui.ctx()
            .animate_value_with_time(card_id, if response.hovered() { 1.0 } else { 0.0 }, 0.10);
    if t > 0.001 {
        // 静置时无描边；悬停才浮出一圈发丝线，作为"可点"的反馈。
        let col = alpha(mix(p.border, p.accent, 0.45), (t * 255.0) as u8);
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(CARD_RADIUS),
            Stroke::new(1.0, col),
            StrokeKind::Inside,
        );
    }
    if response.has_focus() {
        focus_ring(ui, rect, p, CARD_RADIUS);
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    activated(ui, &response) || clicked_button
}

/// 只展示设备真实开放的指标，未知值继续使用占位而非推测。
fn metrics(ui: &mut Ui, p: &Palette, entry: &Entry) {
    let Some(snap) = entry.state.snap.as_ref() else {
        return;
    };
    let wired = entry.info.connection.is_wired();
    let level = battery_level(entry.state.battery, wired);
    let color = battery_color(level, p);
    let current = snap.current_dpi();
    let offline = matches!(entry.state.link, Link::Offline(_));
    let value_col = if offline { p.dim } else { p.text };

    let battery_text = battery_text(entry.state.battery, wired);
    let (battery_text, battery_unit) = if entry.state.battery.is_some() {
        (battery_text.trim_end_matches('%').to_string(), "%")
    } else {
        (battery_text, "")
    };
    let dpi_text = current
        .map(|v| v.to_string())
        .unwrap_or_else(|| "--".into());
    let hz = snap.polling_hz;

    // Only the columns this device can actually fill; a fixed "1000 Hz" on a
    // mouse whose report rate cannot be read would just be a guess.
    struct Col<'a> {
        label: &'a str,
        value: String,
        unit: &'a str,
        color: egui::Color32,
        tip: &'a str,
    }
    let cols = [
        // "有线"不是读数：连接方式已经写在卡头，没读到电量就不占一列。
        // 能力位为 false 时不显示电量列，避免一排永远读不到的 "--"。
        (snap.caps.battery.read && (entry.state.battery.is_some() || !wired)).then_some(Col {
            label: "电量",
            value: battery_text,
            unit: battery_unit,
            color: if offline { p.dim } else { color },
            // 插线时设备照样报电量（而且多半在充电），所以提示只能看这一轮
            // 到底有没有读数，不能只看连接方式——否则会出现"71%"配一句
            // "不显示电量"。
            tip: match entry.state.battery {
                Some(_) => "剩余电量，低于 20% 建议充电",
                None if wired => "设备由数据线供电，这一轮没有读到电量",
                None => "还没读到电量，无线鼠标休眠时常见",
            },
        }),
        snap.caps.dpi.read.then(|| Col {
            label: "当前 DPI",
            value: dpi_text,
            unit: "",
            color: if current.is_some() { value_col } else { p.dim },
            tip: "鼠标灵敏度，数值越高指针移动越快",
        }),
        snap.caps.polling.read.then(|| Col {
            label: "回报率",
            value: hz.to_string(),
            unit: "Hz",
            color: value_col,
            tip: "每秒向电脑上报位置的次数，越高越跟手",
        }),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();

    let total = ui.available_width();
    let gap = 12.0;
    let n = cols.len().max(1) as f32;
    let col_w = (total - gap * (n - 1.0) * 2.0 - 2.0).max(40.0) / n;

    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for (i, c) in cols.iter().enumerate() {
            if i > 0 {
                ui.add_space(gap);
                vrule(ui, p, 4.0, 38.0);
                ui.add_space(gap);
            }
            metric_col(ui, p, col_w, c.label, &c.value, c.unit, c.color, c.tip);
        }
    });
}

/// Devices without a vendor config interface: say so plainly instead of
/// showing three empty metric columns that look like a bug.
///
/// 卡片正文槽位有限：原因说明最多渲染两行，超出自动省略号收尾，不会把
/// 同排卡片挤得不齐。完整文案悬停可见，配置页里仍展示全文。
fn read_only_body(ui: &mut Ui, p: &Palette, reason: Option<&str>) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(RichText::new("只读设备").size(12.0).color(p.text));
        let full = reason.unwrap_or("未检测到厂商配置接口，仅显示连接状态");
        let mut job = egui::text::LayoutJob::simple(
            full.to_owned(),
            egui::FontId::proportional(12.0),
            p.dim,
            ui.available_width(),
        );
        // 两行封顶；egui 会在第二行末尾补省略号（overflow_character）。
        job.wrap.max_rows = 2;
        // 自动的“省略时提示”与下面手写的全文提示会同时弹出两条，关掉自动那条。
        let label = ui.add(egui::Label::new(job).show_tooltip_when_elided(false));
        label.on_hover_text(full);
    });
}

/// 配置持续读取失败：不再播放骨架动画，明确说明还在重试。
fn failed_body(ui: &mut Ui, p: &Palette) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(RichText::new("无法读取配置").size(12.0).color(p.text));
        ui.label(
            RichText::new("设备在线但配置读取失败，正在自动重试")
                .size(12.0)
                .color(p.dim),
        );
    });
}

/// 骨架占据与真实指标相同的位置，读取完成时卡片保持稳定。
fn loading_body(ui: &mut Ui, p: &Palette) {
    let total = ui.available_width();
    let gap = 12.0;
    let col_w = (total - gap * 4.0 - 2.0).max(40.0) / 3.0;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for i in 0..3 {
            ui.allocate_ui_with_layout(Vec2::new(col_w, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.set_width(col_w);
                skeleton(ui, p, col_w * 0.45, 9.0);
                ui.add_space(6.0);
                skeleton(ui, p, col_w * 0.7, 15.0);
                ui.add_space(6.0);
                skeleton(ui, p, col_w * 0.55, 9.0);
            });
            if i < 2 {
                ui.add_space(gap);
                vrule(ui, p, 4.0, 38.0);
                ui.add_space(gap);
            }
        }
    });
}

/// 显示真实扫描进度、最近完成/失败时间和自动检测可用性；不把"刚发起"
/// 误报成"已更新"。
fn sync_text(
    completed: Option<Instant>,
    failed: Option<Instant>,
    auto_detect: bool,
    scanning: bool,
) -> String {
    if scanning {
        return "正在检测设备…".into();
    }
    // 失败是持续状态：要等到下一次成功扫描才清除。2 秒后就恢复“自动检测
    // 已开启”会让用户以为列表可靠，而它可能已经陈旧或缺失。
    let failed_is_newest = failed.is_some_and(|f| completed.is_none_or(|c| f > c));
    if failed_is_newest {
        return "上次检测失败，请重新扫描".into();
    }
    match completed {
        Some(t) => {
            let s = t.elapsed().as_secs();
            if s < 3 {
                "刚刚更新".into()
            } else if s < 60 {
                format!("{s} 秒前更新")
            } else {
                format!("{} 分钟前更新", s / 60)
            }
        }
        None if !auto_detect => "自动检测不可用，请手动扫描".into(),
        None => "设备自动检测已开启".into(),
    }
}

/// 空列表页那句"支持范围"文案，从设备总表生成。
fn supported_summary() -> String {
    let names = |writable: Option<bool>| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for d in driver::profiles()
            .iter()
            .filter(|d| d.driver.map(|spec| spec.writable) == writable)
        {
            let name = display_name(d);
            // 同一型号的"接收器 / 插线"是两条 profile，但只该念一次。
            if !out.contains(&name) {
                out.push(name);
            }
        }
        out
    };
    let mut text = format!("可配置 {}", names(Some(true)).join("、"));
    let read_only = names(Some(false));
    if !read_only.is_empty() {
        text.push_str(&format!("，可读取参数 {}", read_only.join("、")));
    }
    let identified = names(None);
    if !identified.is_empty() {
        text.push_str(&format!("，{} 仅识别", identified.join("、")));
    }
    // 未登记型号也可能被通用通道只读接管（罗技 HID++），所以不能说"只显示
    // 身份"；这里只承诺"不会写入"，能力细节留给各自的设备卡片。
    text.push_str("；其余外部 HID 设备只读，不会写入设置");
    text
}

/// 品牌名已在型号里（RK98）时不重复，避免出现"RK RK98"这种叠词。
fn display_name(d: &DeviceProfile) -> String {
    if d.model.contains(d.brand) {
        d.model.to_string()
    } else {
        format!("{} {}", d.brand, d.model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 上游授权的 GPW 运行态可写，归入可配置；无驱动的只读型号仍归入仅识别。
    #[test]
    fn summary_keeps_upstream_writable_gpw_in_configurable() {
        let gpw = driver::profile(0x046D, 0xC088).expect("GPW 有线应有注册项");
        assert!(gpw.driver.is_some_and(|spec| spec.writable));
        let text = supported_summary();
        let sections: Vec<&str> = text.split('，').collect();
        let configurable = sections
            .iter()
            .find(|section| section.starts_with("可配置 "))
            .expect("应有可配置设备");
        assert!(configurable.contains("Rapoo VT1 Pro"));
        assert!(configurable.contains("Logitech Lightspeed 接收器"));
        assert!(configurable.contains(&display_name(gpw)), "{text}");
        let identified = sections
            .iter()
            .find(|section| section.contains("仅识别"))
            .expect("应有仅识别设备");
        assert!(identified.contains("AULA F87"));
        assert!(!identified.contains(&display_name(gpw)), "{text}");
    }

    /// 总表里每台设备都得在这句话里出现，别让新增型号在首页"隐身"。
    #[test]
    fn summary_lists_every_supported_device_once() {
        let text = supported_summary();
        assert!(text.starts_with("可配置 "));
        assert!(text.ends_with("；其余外部 HID 设备只读，不会写入设置"));
        for d in driver::profiles() {
            assert!(text.contains(&display_name(d)), "缺少 {}", d.model);
        }
        // "RK98" 里已含品牌缩写，不能再叠出 "RK RK98"。
        assert!(!text.contains("RK RK98"));
        assert!(text.contains("可配置 Rapoo VT1 Pro、Logitech Lightspeed 接收器"));
        assert!(
            text.contains("AULA F87、RK98、BY Tech 通用有线键盘 仅识别"),
            "{text}"
        );
    }
}
