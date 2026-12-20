//! 从 `mod` 拆出的单元测试模块。

use super::*;
use crate::driver::Layout;

/// 内置数据必须能解析；已知条目的相对顺序不能变（首页支持文案按它生成），
/// 但允许在任意位置追加合法型号，新增设备不应因此让测试失败。
#[test]
fn embedded_data_parses_and_keeps_known_order() {
    let all: Vec<(u16, u16)> = profiles().iter().map(|p| (p.vid, p.pid)).collect();
    assert!(!all.is_empty(), "至少要有内置型号");
    let mut seen = std::collections::BTreeSet::new();
    for &id in &all {
        assert!(seen.insert(id), "VID:PID 重复：{:04X}:{:04X}", id.0, id.1);
    }

    let mut cursor = 0;
    for known in [
        (0x24AE, 0x1214),
        (0x24AE, 0x4414),
        (0x046D, 0xC53F),
        (0x3554, 0xFA09),
        (0x25A7, 0xFA70),
        (0x258A, 0x010C),
    ] {
        let found = all[cursor..]
            .iter()
            .position(|&id| id == known)
            .unwrap_or_else(|| panic!("已知型号 {:04X}:{:04X} 缺失或被重排", known.0, known.1));
        cursor += found + 1;
    }
    assert_eq!(fallbacks().len(), 1);
}

/// 型号差异全部来自数据：协议、布局、范围都能从同一处查到。
#[test]
fn profiles_carry_driver_spec_and_limits() {
    let vt1 = profile(0x24AE, 0x1214).expect("VT1 Pro profile");
    let spec = vt1.driver.expect("writable");
    assert_eq!(spec.protocol.name(), "rapoo");
    let Layout::Rapoo(layout) = spec.protocol.layout() else {
        panic!("VT1 Pro 必须带 Rapoo 布局");
    };
    assert_eq!(layout.name, "vt1-pro");
    // 两条注册项（接收器 / 有线）引用的必须是同一份布局。
    let wired = profile(0x24AE, 0x4414).expect("VT1 Pro 有线身份");
    let Layout::Rapoo(wired_layout) = wired.driver.expect("writable").protocol.layout() else {
        panic!("有线身份必须带 Rapoo 布局");
    };
    assert!(std::ptr::eq(layout, wired_layout));
    assert_eq!(layout.poll_addr, 0x0880);
    assert_eq!(layout.max_stages, 7);
    assert_eq!(spec.limits.dpi, (100, 26000));
    assert_eq!(spec.limits.polling_hz, &[125, 250, 500, 1000]);
    assert_eq!(
        spec.limits.lod_scale,
        LodScale {
            base_tenths: 9,
            step_tenths: 1
        }
    );
    assert_eq!(spec.limits.lod_recommended, Some((1, 3)));

    let logitech = profile(0x046D, 0xC53F).expect("Lightspeed profile");
    let spec = logitech.driver.expect("writable");
    let Layout::Hidpp(Some(layout)) = spec.protocol.layout() else {
        panic!("G304 必须有已验证的 HID++ 布局");
    };
    // 布局来自 devices.toml 的 [[hidpp_layout]]，不再是 Rust 常量。
    assert_eq!(layout.sector_len, 255);
    assert_eq!(layout.tail_read_at, 239);
    assert_eq!(layout.tail_overlap, 1);
    assert_eq!(layout.read_chunk, 16);
    assert_eq!(layout.write_chunk, 16);
    assert_eq!(layout.report_rate_at, 0);
    assert_eq!(layout.default_index_at, 1);
    assert_eq!(layout.dpi_at, 3);
    assert_eq!(layout.stages, 5);
    assert!(layout.zeroed_reply_swid);
    assert_eq!(layout.name_contains, "g304");
    // 能力也来自数据：这份固件没有传感器调参。
    assert!(spec.caps.dpi.write);
    assert!(spec.caps.dpi_stages.write);
    assert!(spec.caps.polling.write);
    assert_eq!(spec.caps.lod, Access::NONE);
    assert!(spec.caps.battery.read);
    assert_eq!(spec.limits.dpi, (200, 12000));

    assert!(profile(0x25A7, 0xFA70).is_some_and(|p| p.driver.is_none()));
}

/// 配置域目前只覆盖鼠标：带驱动的 profile 只能是鼠标或以接收器身份
/// 承载鼠标的设备；键盘必须保持只读并说明原因。
#[test]
fn keyboard_profiles_stay_read_only() {
    for p in profiles() {
        if p.driver.is_some() {
            assert!(
                matches!(p.kind, DeviceType::Mouse | DeviceType::Receiver),
                "{} 带驱动但不是鼠标/接收器；配置域只覆盖鼠标",
                p.model
            );
        }
        if p.kind == DeviceType::Keyboard {
            assert!(p.driver.is_none(), "{} 是键盘，必须保持只读", p.model);
            assert!(p.reason.is_some(), "{} 只读但没写原因", p.model);
        }
    }
}

/// 每台设备都要有明确的形态，首页图标不能退化成“未知设备”。
#[test]
fn profiles_declare_device_type() {
    assert_eq!(
        profile(0x24AE, 0x1214).map(|p| p.kind),
        Some(DeviceType::Mouse)
    );
    assert_eq!(
        profile(0x24AE, 0x4414).map(|p| p.kind),
        Some(DeviceType::Mouse)
    );
    assert_eq!(
        profile(0x046D, 0xC53F).map(|p| p.kind),
        Some(DeviceType::Receiver)
    );
    for (vid, pid) in [(0x3554u16, 0xFA09u16), (0x25A7, 0xFA70), (0x258A, 0x010C)] {
        assert_eq!(
            profile(vid, pid).map(|p| p.kind),
            Some(DeviceType::Keyboard)
        );
    }
}

/// 插线是另一个 PID：不登记它，用户拔掉接收器改用线连时设备会整个从
/// 列表里消失（`hid::enumerate` 只保留表里的设备）。
#[test]
fn wired_variants_are_registered_next_to_the_receiver() {
    let wireless = profile(0x24AE, 0x1214).expect("2.4G profile");
    let wired = profile(0x24AE, 0x4414).expect("wired profile");
    assert!(!wireless.wired);
    assert!(wired.wired);
    assert_eq!((wireless.brand, wireless.model), (wired.brand, wired.model));
    assert!(wired.driver.is_some_and(|s| s.protocol.name() == "rapoo"));
    assert_eq!(
        wired.driver.map(|s| s.limits),
        wireless.driver.map(|s| s.limits)
    );
}

/// 每条注册项都要能追溯到证据：没有资料来源的条目不能进表。
#[test]
fn every_entry_cites_its_evidence() {
    for p in profiles() {
        assert!(!p.source.is_empty(), "{} 没有资料来源", p.model);
    }
    for f in fallbacks() {
        assert!(!f.source.is_empty(), "{:04X} 回退没有资料来源", f.vid);
    }
}

/// 回退条目只能读：协议走 HID++ 但不套任何型号布局，能力由设备自报的
/// 特性号决定。它不进 `profiles()`，因此不会参与身份匹配和支持文案。
#[test]
fn generic_fallback_is_read_only() {
    let f = fallback(0x046D).expect("罗技必须有无真机也能用的通用通道");
    assert_eq!(f.spec.protocol.name(), "hidpp");
    assert_eq!(f.spec.protocol.layout(), Layout::Hidpp(None));
    assert_eq!(f.evidence, Verification::Imported);
    assert!(!f.spec.writable, "未验证型号不能开写入");
    assert!(!f.evidence.allows_writes());
    assert!(!f.reason.is_empty(), "只读设备必须说明原因");
    assert!(fallback(0x3554).is_none(), "没有协议资料的厂商不该进回退表");
}

/// 既有写入仍由真机证据开放；上游运行态授权必须保持独立布局与证据标记。
#[test]
fn write_policy_follows_verification() {
    for p in profiles() {
        let Some(spec) = p.driver else { continue };
        if let Layout::HidppRuntime(layout) = spec.protocol.layout() {
            assert_eq!(p.evidence, Verification::Imported);
            match layout.wireless_pid {
                None => assert!(p.wired && p.kind == DeviceType::Mouse),
                Some(_) => assert!(!p.wired && p.kind == DeviceType::Receiver),
            }
            assert!(spec.writable);
            assert!(!spec.caps.dpi_stages.read);
            assert!(!spec.caps.has_sensor_settings());
            continue;
        }
        if spec.writable {
            assert!(
                matches!(
                    spec.protocol.layout(),
                    Layout::Rapoo(_) | Layout::Hidpp(Some(_))
                ),
                "{} 可写但没有已验证布局",
                p.model
            );
        }
        assert_eq!(
            spec.writable,
            p.evidence.allows_writes(),
            "{} 的写入策略与验证等级不一致",
            p.model
        );
    }
    for f in fallbacks() {
        assert!(!f.spec.writable, "{:04X} 回退必须只读", f.vid);
    }
}

/// 五档是一条证据链：名字稳定（报告对外契约）、只向上开放写入、只有最高
/// 一档宣称持久化。`ALL` 与变体必须一一对应，加档时漏改一处就会在这里失败。
#[test]
fn verification_levels_form_an_evidence_chain() {
    assert_eq!(Verification::ALL.len(), 5);
    let levels = [
        Verification::Identified,
        Verification::Imported,
        Verification::ReadVerified,
        Verification::WriteVerified,
        Verification::PersistVerified,
    ];
    for (level, label) in levels.iter().zip(Verification::ALL) {
        assert_eq!(level.label(), label, "变体与 ALL 的顺序不一致");
        assert_eq!(Verification::parse(label).unwrap(), *level, "标签往返");
    }
    // 写入只有最后两档开放；持久化只有最后一档。
    assert!(!Verification::Identified.allows_writes());
    assert!(!Verification::Imported.allows_writes());
    assert!(!Verification::ReadVerified.allows_writes());
    assert!(Verification::WriteVerified.allows_writes());
    assert!(Verification::PersistVerified.allows_writes());
    assert!(!Verification::WriteVerified.allows_persistence());
    assert!(Verification::PersistVerified.allows_persistence());

    let err = Verification::parse("capture_verified").expect_err("未知等级必须报错");
    assert!(
        err.contains("read_verified"),
        "错误信息要列出全部取值：{err}"
    );
}

/// 读取已验证只说明"读得对"，写入仍要关：这条和"导入"一样只读。
#[test]
fn read_verified_rejects_write_caps() {
    let mut body = read_only_mouse_entry(0x1111, 0x2222, "read_verified");
    body.push_str(&mouse_caps("rw"));
    let err = parse_one(&body).expect_err("read_verified + rw 必须报错");
    assert!(err.contains("caps 声明了写入"), "{err}");
}

/// 写入已验证与持久化已验证都要求引用布局：没有布局只能改运行态，
/// 兑现不了这两个等级里的任何一个。
#[test]
fn both_write_levels_require_a_layout() {
    for evidence in ["write_verified", "persist_verified"] {
        let mut body = read_only_mouse_entry(0x1111, 0x2222, evidence);
        body.push_str(&mouse_caps("rw"));
        let err = parse_one(&body).expect_err("可写等级没有布局必须报错");
        assert!(err.contains(evidence), "错误信息要写出具体等级：{err}");
        assert!(err.contains("布局"), "{err}");
    }
}

/// 带驱动却一项都读不出来，界面上只会有一个空页面。
#[test]
fn rejects_caps_without_any_read() {
    let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported");
    body.push_str(
        r#"
[device.caps]
dpi = "none"
"#,
    );
    let err = parse_one(&body).expect_err("没有任何可读项必须报错");
    assert!(err.contains("没有任何可读项"), "{err}");
}

/// 只支持 DPI 的鼠标不该被逼着编造回报率/防抖/休眠/LOD 的范围：
/// 省略的项在 Limits 里是空值，界面也不会渲染对应控件。
#[test]
fn limits_may_omit_what_caps_never_claim() {
    let body = format!(
        r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "DPI only"
kind = "mouse"
protocol = "hidpp"
layout = "dpi-only"
evidence = "write_verified"
source = "单元测试"

[device.limits]
dpi = [100, 12000]

[device.caps]
dpi = "rw"
dpi_stages = "rw"
battery = "r"
{}"#,
        hidpp_layout_block("dpi-only")
    );
    let registry = parse_one(&body).expect("只声明 DPI 的条目必须可解析");
    let spec = registry.devices[0].driver.expect("带驱动");
    assert_eq!(spec.limits.dpi, (100, 12000));
    assert!(spec.limits.polling_hz.is_empty());
    assert_eq!(spec.limits.debounce, (0, 0));
    assert_eq!(spec.limits.sleep, (0, 0));
    assert_eq!(spec.limits.lod, (0, 0));
    assert_eq!(spec.limits.lod_scale, LodScale::UNKNOWN);
    assert!(spec.limits.lod_recommended.is_none());
}

/// 反过来，能力位开了却不给范围，界面就会拿到 0–0 的滑块。
#[test]
fn rejects_missing_range_for_claimed_capability() {
    let cases = [
        ("polling_hz", "polling", "回报率"),
        ("debounce", "debounce_press", "debounce"),
        ("sleep", "sleep", "sleep"),
        ("lod", "lod", "lod"),
    ];
    for (field, cap, why) in cases {
        let body = format!(
            r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
layout = "ok"
evidence = "write_verified"
source = "单元测试"

[device.limits]
dpi = [100, 12000]

[device.caps]
dpi = "rw"
battery = "r"
{cap} = "rw"
{}"#,
            hidpp_layout_block("ok")
        );
        let err = parse_one(&body).expect_err("缺范围必须报错");
        assert!(err.contains(field), "错误信息要点出 {field}：{err}");
        assert!(err.contains(why) || err.contains("caps 声明了"), "{err}");
    }
}

/// LOD 的比例尺与推荐值离开 LOD 范围就没有意义。
#[test]
fn rejects_lod_metadata_without_lod_range() {
    let body = format!(
        r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
layout = "ok"
evidence = "write_verified"
source = "单元测试"

[device.limits]
dpi = [100, 12000]
lod_scale = {{ base_tenths = 9, step_tenths = 1 }}

[device.caps]
dpi = "rw"
battery = "r"
{}"#,
        hidpp_layout_block("ok")
    );
    let err = parse_one(&body).expect_err("没有 lod 却写 lod_scale 必须报错");
    assert!(err.contains("lod_scale"), "{err}");
}

/// 数据文件里解析出来的 HID++ 布局必须自洽：扇区偏移落在扇区内，
/// 尾读规则覆盖末尾。校验在加载期做，这里再对内置数据兜一层——
/// 免得有人为了“让它跑起来”把校验删了。
#[test]
fn referenced_layouts_are_consistent() {
    for p in profiles() {
        let Some(spec) = p.driver else { continue };
        if let Layout::Hidpp(Some(layout)) = spec.protocol.layout() {
            assert!(
                layout.stages >= 1 && layout.stages <= 8,
                "{} 的档位数越界",
                p.model
            );
            assert!(
                layout.dpi_at + layout.stages * 2 <= layout.sector_len,
                "{} 的 DPI 表超出扇区",
                p.model
            );
            assert!(
                layout.tail_read_at < layout.sector_len
                    && layout.tail_read_at + layout.read_chunk >= layout.sector_len,
                "{} 的尾读规则覆盖不到扇区末尾",
                p.model
            );
            assert!(
                layout.read_chunk > 0 && layout.write_chunk > 0,
                "{} 的分块大小为 0",
                p.model
            );
        }
    }
}

/// 为测试片段补当前 schema，旧 schema 的拒绝另有专门用例。
fn parse_one(body: &str) -> Result<Registry, String> {
    parse(&format!("schema = {SCHEMA}\n{body}"))
}

/// 上游运行态授权的最小片段，能力和身份供边界测试分别修改。
fn runtime_mouse_entry() -> String {
    r#"
[[hidpp_runtime_layout]]
name = "runtime"
name_contains = "Pro Wireless"

[[device]]
vid = 0x046D
pid = 0xC088
brand = "Logitech"
model = "G Pro Wireless"
kind = "mouse"
wired = true
protocol = "hidpp"
layout = "runtime"
evidence = "imported"
write_policy = "upstream_runtime"
source = "https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/hidpp20.c"

[device.limits]
dpi = [100, 25600]
polling_hz = [125, 250, 500, 1000]

[device.caps]
dpi = "rw"
polling = "rw"
battery = "r"
"#
        .into()
}

/// 真机证据保持 imported，具体有线型号的运行态授权才能打开写入。
#[test]
fn gpw_wired_runtime_does_not_register_a_logical_id_as_usb() {
    let gpw = profile(0x046D, 0xC088).expect("GPW 有线型号");
    let spec = gpw.driver.expect("GPW 运行态驱动");
    assert_eq!(gpw.evidence, Verification::Imported);
    assert!(!gpw.evidence.allows_writes());
    assert!(gpw.wired && spec.writable);
    let Layout::HidppRuntime(layout) = spec.protocol.layout() else {
        panic!("GPW 不得借用板载布局");
    };
    assert_eq!(layout.name, "gpw-runtime");
    assert_eq!(layout.name_contains, "pro wireless");
    assert_eq!(layout.wireless_pid, None);
    assert_eq!(layout.usb_pid, None);
    assert!(spec.caps.dpi.write && spec.caps.polling.write);
    assert!(!spec.caps.dpi_stages.read);
    assert!(!spec.caps.has_sensor_settings());
    assert!(
        profile(0x046D, 0x4079).is_none(),
        "逻辑无线 ID 不是接收器 USB PID"
    );
}

/// 接收器 USB 身份与无线逻辑身份分开，权限仍由实际配对快照确认。
#[test]
fn gpw_receiver_has_a_bound_model_and_potential_runtime_permission() {
    let receiver = profile(0x046D, 0xC539).expect("C539 接收器");
    let spec = receiver.driver.expect("接收器运行态驱动");
    assert_eq!(receiver.evidence, Verification::Imported);
    assert!(receiver.kind == DeviceType::Receiver && !receiver.wired);
    assert!(spec.writable);
    let Layout::HidppRuntime(layout) = spec.protocol.layout() else {
        panic!("接收器不能套用板载布局");
    };
    assert_eq!(layout.wireless_pid, Some(0x4079));
    assert_eq!(layout.usb_pid, Some(0xC088));
    assert!(profile(0x046D, 0x4079).is_none());
    assert!(!spec.caps.dpi_stages.read && !spec.caps.has_sensor_settings());
}

/// 基于已有有线测试片段构造接收器，只改变运输方式与明确的逻辑身份。
fn runtime_receiver_entry() -> String {
    runtime_mouse_entry()
        .replace(
            "name_contains = \"Pro Wireless\"",
            "name_contains = \"Pro Wireless\"\nwireless_pid = 0x4079\nusb_pid = 0xC088",
        )
        .replace("\npid = 0xC088\n", "\npid = 0xC539\n")
        .replace("kind = \"mouse\"", "kind = \"receiver\"")
        .replace("wired = true", "wired = false")
}

/// 没有逻辑身份的接收器不能借上游策略给所有配对设备开放写入。
#[test]
fn runtime_receiver_policy_requires_a_model_binding() {
    assert!(parse_one(&runtime_receiver_entry()).is_ok());
    for body in [
        runtime_receiver_entry().replace("wireless_pid = 0x4079\n", ""),
        runtime_receiver_entry().replace("kind = \"receiver\"", "kind = \"mouse\""),
        runtime_receiver_entry().replace("wired = false", "wired = true"),
        runtime_receiver_entry().replace("wireless_pid = 0x4079", "wireless_pid = 0"),
        runtime_receiver_entry().replace("usb_pid = 0xC088", "usb_pid = 0"),
    ] {
        assert!(parse_one(&body).is_err(), "缺失或矛盾的身份约束必须拒绝");
    }
}

/// 无线上游布局默认仍只读，不能单靠逻辑型号声明写入。
#[test]
fn receiver_layout_without_write_policy_stays_read_only() {
    let body = runtime_receiver_entry()
        .replace("write_policy = \"upstream_runtime\"\n", "")
        .replace("\"rw\"", "\"r\"");
    let registry = parse_one(&body).expect("只读接收器布局");
    assert!(!registry.devices[0].driver.unwrap().writable);
}

/// 缺少任一身份或证据前提，都不能通过写入策略绕过默认只读。
#[test]
fn runtime_write_policy_rejects_other_evidence_or_unbound_identities() {
    for (from, to, expected) in [
        (
            "evidence = \"imported\"",
            "evidence = \"write_verified\"",
            "imported",
        ),
        ("wired = true", "wired = false", "有线鼠标"),
        ("kind = \"mouse\"", "kind = \"receiver\"", "有线鼠标"),
        ("pid = 0xC088", "pid = 0", "VID:PID"),
        (
            "layout = \"runtime\"",
            "layout = \"none\"",
            "hidpp_runtime_layout",
        ),
    ] {
        let body = runtime_mouse_entry().replace(from, to);
        let err = parse_one(&body).expect_err("越过运行态边界必须拒绝");
        assert!(err.contains(expected), "{from}: {err}");
    }
    let body = runtime_mouse_entry().replace("https://", "local:");
    assert!(parse_one(&body).unwrap_err().contains("HTTPS"));
}

/// 明确的上游授权不能扩展为档位、传感器或板载保存能力。
#[test]
fn runtime_write_policy_rejects_non_runtime_caps() {
    for extra in [
        "dpi_stages = \"rw\"",
        "lod = \"r\"",
        "motion_sync = \"rw\"",
        "sleep = \"r\"",
    ] {
        let body = format!("{}\n{extra}\n", runtime_mouse_entry());
        let err = parse_one(&body).expect_err("非运行态能力必须拒绝");
        assert!(err.contains("只允许 DPI / 回报率"), "{err}");
    }
}

/// 运行态布局可以只读导入，写入必须单独声明授权。
#[test]
fn runtime_layout_is_read_only_without_explicit_policy() {
    let body = runtime_mouse_entry()
        .replace("write_policy = \"upstream_runtime\"\n", "")
        .replace("\"rw\"", "\"r\"");
    let registry = parse_one(&body).expect("运行态布局允许只读导入");
    assert!(!registry.devices[0].driver.unwrap().writable);
    let invalid = body.replace("dpi = \"r\"", "dpi = \"rw\"");
    assert!(parse_one(&invalid).unwrap_err().contains("caps 声明了写入"));
}

/// 厂商回退没有准确型号身份，不能引用运行态型号布局。
#[test]
fn generic_fallback_cannot_reference_a_runtime_layout() {
    let body = format!(
        r#"{}
[[fallback]]
vid = 0x046D
protocol = "hidpp"
layout = "runtime"
evidence = "imported"
source = "上游协议"
reason = "通用只读"
[fallback.limits]
dpi = [100, 25600]
[fallback.caps]
dpi = "r"
"#,
        runtime_mouse_entry()
    );
    assert!(parse_one(&body)
        .unwrap_err()
        .contains("不能引用运行态型号布局"));
}

/// 新字段改变授权语义，旧 schema 必须明确拒绝。
#[test]
fn rejects_schema_before_runtime_write_policy() {
    let old = format!("schema = 3\n{}", runtime_mouse_entry());
    assert!(parse(&old).unwrap_err().contains("不支持的 schema 3"));
}

/// 可写鼠标条目的最小合法片段：能力全开、用于验证「数据与证据一致」。
fn mouse_caps(access: &str) -> String {
    format!(
        r#"
[device.caps]
dpi = "{access}"
dpi_stages = "{access}"
polling = "{access}"
battery = "r"
"#
    )
}

/// 一份结构合法、能挂到 HID++ 条目上的扇区布局。
fn hidpp_layout_block(name: &str) -> String {
    format!(
        r#"
[[hidpp_layout]]
name = "{name}"
name_contains = "test mouse"
sector_len = 255
tail_read_at = 239
tail_overlap = 1
read_chunk = 16
write_chunk = 16
report_rate_at = 0
default_index_at = 1
dpi_at = 3
stages = 5
"#
    )
}

/// 从内置合法布局建立边界测试，避免测试数据与真实注册表各自演化。
fn test_hidpp_layout() -> HidppLayoutEntry {
    let file: File = toml::from_str(DEVICES_TOML).expect("内置注册表语法");
    file.hidpp_layouts
        .into_iter()
        .next()
        .expect("内置 HID++ 布局")
}

/// 接收器身份不能证明配对鼠标型号，可写布局必须有明确身份条件。
#[test]
fn writable_hidpp_layouts_require_a_name_constraint() {
    for evidence in ["write_verified", "persist_verified"] {
        for name in [None, Some(""), Some("   ")] {
            let mut body = read_only_mouse_entry(0x1111, 0x2222, evidence).replace(
                "protocol = \"hidpp\"",
                "protocol = \"hidpp\"\nlayout = \"test\"",
            );
            body.push_str(&mouse_caps("rw"));
            let layout = hidpp_layout_block("test").replace("name_contains = \"test mouse\"\n", "");
            body.push_str(&layout);
            if let Some(name) = name {
                body.push_str(&format!("name_contains = \"{name}\"\n"));
            }
            let err = parse_one(&body).expect_err("可写布局缺少身份条件必须拒绝");
            assert!(err.contains("非空 name_contains"), "{err}");
        }
    }
}

/// 未验证布局只读时不需要写入身份条件，已有通用读取仍可工作。
#[test]
fn read_only_hidpp_layouts_may_omit_a_name_constraint() {
    let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported").replace(
        "protocol = \"hidpp\"",
        "protocol = \"hidpp\"\nlayout = \"test\"",
    );
    body.push_str(&mouse_caps("r"));
    body.push_str(&hidpp_layout_block("test").replace("name_contains = \"test mouse\"\n", ""));
    let registry = parse_one(&body).expect("只读布局可以没有写入身份条件");
    assert!(!registry.devices[0].driver.expect("只读驱动").writable);
}

/// 正常尾读和恰好对齐的尾读都必须完整拼接，型号条件先去除空白。
#[test]
fn hidpp_layouts_accept_aligned_tail_reads_and_trim_names() {
    for (sector_len, tail_read_at, tail_overlap) in [(255, 239, 1), (256, 240, 0)] {
        let mut entry = test_hidpp_layout();
        entry.sector_len = sector_len;
        entry.tail_read_at = tail_read_at;
        entry.tail_overlap = tail_overlap;
        entry.name_contains = Some("  G304  ".into());
        let layout = hidpp_layout(&entry).expect("完整覆盖的尾读必须合法");
        assert_eq!(layout.name_contains, "G304");
        assert_eq!(layout.write_chunk, HIDPP_PAYLOAD_LEN);
    }
}

/// 非协议载荷大小会造成漏读或写入截断，必须在设备打开前拒绝。
#[test]
fn hidpp_layouts_reject_unsupported_chunk_sizes() {
    for read_chunk in [0, 8, 32, usize::MAX] {
        let mut entry = test_hidpp_layout();
        entry.read_chunk = read_chunk;
        let err = hidpp_layout(&entry).expect_err("错误读块大小必须拒绝");
        assert!(err.contains("read_chunk"), "{err}");
    }
    for write_chunk in [0, 1, 8, 15, 17, usize::MAX] {
        let mut entry = test_hidpp_layout();
        entry.write_chunk = write_chunk;
        let err = hidpp_layout(&entry).expect_err("可能补零或截断写入的块大小必须拒绝");
        assert!(err.contains("write_chunk"), "{err}");
    }
}

/// 错误的尾读覆盖或重叠不能生成错位扇区，极端值也不能导致算术 panic。
#[test]
fn hidpp_layouts_reject_invalid_tail_coverage_and_overlap() {
    for (tail_read_at, tail_overlap) in [
        (238, 2),
        (240, 0),
        (239, 0),
        (239, 16),
        (239, usize::MAX),
        (usize::MAX, 1),
    ] {
        let mut entry = test_hidpp_layout();
        entry.tail_read_at = tail_read_at;
        entry.tail_overlap = tail_overlap;
        assert!(
            hidpp_layout(&entry).is_err(),
            "尾读 {tail_read_at}/{tail_overlap} 必须拒绝"
        );
    }
}

/// 社区数据的超大偏移与档位数只能报校验错误，不能溢出或截断成协议长度。
#[test]
fn hidpp_layouts_reject_overflowing_sizes_and_offsets() {
    for field in ["stages", "dpi_at", "sector_len"] {
        let mut entry = test_hidpp_layout();
        match field {
            "stages" => entry.stages = usize::MAX,
            "dpi_at" => entry.dpi_at = usize::MAX,
            "sector_len" => entry.sector_len = usize::MAX,
            _ => unreachable!(),
        }
        let err = hidpp_layout(&entry).expect_err("超大布局参数必须拒绝");
        assert!(err.contains(field) || err.contains("DPI 表越界"), "{err}");
    }
}

fn read_only_entry(vid: u16, pid: u16) -> String {
    format!(
        r#"
[[device]]
vid = 0x{vid:04X}
pid = 0x{pid:04X}
brand = "Test"
model = "K"
kind = "keyboard"
evidence = "identified"
reason = "测试用只读条目"
source = "单元测试"
"#
    )
}

/// 带 protocol 的鼠标条目，不含 caps / hidpp：由调用方按测试意图拼。
fn read_only_mouse_entry(vid: u16, pid: u16, evidence: &str) -> String {
    format!(
        r#"
[[device]]
vid = 0x{vid:04X}
pid = 0x{pid:04X}
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
evidence = "{evidence}"
source = "单元测试"

[device.limits]
dpi = [100, 26000]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
"#
    )
}

/// 重复 VID:PID 必须在解析阶段拒绝：`profile()` 只返回第一个匹配，重复
/// 会让后面的条目永远不可达。
#[test]
fn rejects_duplicate_ids() {
    let mut body = read_only_entry(0x1111, 0x2222);
    body.push_str(&read_only_entry(0x1111, 0x2222));
    let err = parse_one(&body).expect_err("重复 ID 必须报错");
    assert!(err.contains("重复"), "{err}");
}

/// 布局名写错是社区 PR 最容易犯的错：要报出可用取值，而不是静默降级。
#[test]
fn rejects_unknown_layouts() {
    let body = r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "rapoo"
layout = "vt2"
evidence = "imported"
source = "单元测试"

[device.limits]
dpi = [100, 26000]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
"#;
    let err = parse_one(body).expect_err("引用不存在的布局必须报错");
    assert!(err.contains("布局 \"vt2\" 不存在"), "{err}");
    assert!(
        err.contains("rapoo_layout"),
        "错误信息要指出该写在哪：{err}"
    );
}

/// 布局不能跨协议借用：把雷柏地址表挂到 HID++ 上，两边都不会报错，
/// 只会全部读到垃圾。
#[test]
fn rejects_a_layout_from_another_protocol() {
    let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported");
    body.push_str(&mouse_caps("r"));
    body.push_str(
        r#"
[[rapoo_layout]]
name = "shared"
poll_addr = 0x0880
lod_addr = 0x0884
dpi_x_addr = 0x0888
dpi_y_addr = 0x08C8
active_stage_addr = 0x0898
debounce_addr = 0x08C0
flags_offset = 3
stage_count_at = 14
active_stage_at = 16
dpi_read_len = 24
max_stages = 7
battery_link_flags = [1, 2]
write_ack = 0x00
commit_ack = 0x7D
debounce_press_at = 0
debounce_release_at = 1
sleep_at = 2
line_flag = 0x01
wave_flag = 0x02
"#,
    );
    body = body.replace(
        "protocol = \"hidpp\"",
        "protocol = \"hidpp\"\nlayout = \"shared\"",
    );
    let err = parse_one(&body).expect_err("跨协议布局必须报错");
    assert!(err.contains("属于 rapoo 协议"), "{err}");
}

/// 雷柏布局的读长度、档位索引与修正标志位必须在加载期自洽：读帧数据区只有
/// 28 字节，写后确认按 4 字节块比对，档位数字段也不能压进档位数据区。
#[test]
fn rejects_inconsistent_rapoo_layout() {
    let layout = r#"
[[rapoo_layout]]
name = "probe"
poll_addr = 0x0880
lod_addr = 0x0884
dpi_x_addr = 0x0888
dpi_y_addr = 0x08C8
active_stage_addr = 0x0898
debounce_addr = 0x08C0
flags_offset = 3
stage_count_at = 14
active_stage_at = 16
dpi_read_len = 24
max_stages = 7
battery_link_flags = [1, 2]
write_ack = 0x00
commit_ack = 0x7D
debounce_press_at = 0
debounce_release_at = 1
sleep_at = 2
line_flag = 0x01
wave_flag = 0x02
"#;
    let device = |layout_name: &str| {
        format!(
            r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "rapoo"
layout = "{layout_name}"
evidence = "imported"
source = "单元测试"

[device.limits]
dpi = [100, 26000]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
{}
"#,
            mouse_caps("r")
        )
    };
    assert!(parse_one(&format!("{layout}{}", device("probe"))).is_ok());

    for (from, to, expect) in [
        ("dpi_read_len = 24", "dpi_read_len = 30", "上限 28"),
        ("dpi_read_len = 24", "dpi_read_len = 22", "4 的倍数"),
        ("stage_count_at = 14", "stage_count_at = 12", "档位数据区"),
        ("active_stage_at = 16", "active_stage_at = 13", "档位数据区"),
        ("line_flag = 0x01", "line_flag = 0x00", "不能为 0"),
        ("wave_flag = 0x02", "wave_flag = 0x01", "不能相同"),
        ("dpi_x_addr = 0x0888", "dpi_x_addr = 0x088A", "4 字节对齐"),
        (
            "active_stage_addr = 0x0898",
            "active_stage_addr = 0x08B0",
            "dpi_x 读块",
        ),
        ("poll_addr = 0x0880", "poll_addr = 0xFFFFFFFC", "溢出"),
    ] {
        let broken = layout.replace(from, to);
        let err =
            parse_one(&format!("{broken}{}", device("probe"))).expect_err("坏布局必须在加载期拒绝");
        assert!(err.contains(expect), "{from} -> {to}：{err}");
    }
}

/// HID++ 布局的可编辑区不能压到 CRC 尾区或彼此重叠，否则写入回读看不到
/// 该字段，却可能把 CRC 当作“已确认”。
#[test]
fn rejects_hidpp_layout_fields_over_crc_tail_or_each_other() {
    let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported");
    body.push_str(&mouse_caps("r"));
    body.push_str(&hidpp_layout_block("broken"));
    body = body.replace(
        "protocol = \"hidpp\"",
        "protocol = \"hidpp\"\nlayout = \"broken\"",
    );
    assert!(parse_one(&body).is_ok());
    for (from, to, expect) in [
        ("default_index_at = 1", "default_index_at = 254", "CRC 尾区"),
        ("report_rate_at = 0", "report_rate_at = 3", "可编辑区重叠"),
    ] {
        let broken = body.replace(from, to);
        let err = parse_one(&broken).expect_err("坏布局必须加载期拒绝");
        assert!(err.contains(expect), "{from} -> {to}：{err}");
    }
}

/// 两个协议都没有电量写入命令：`battery = "rw"` 必须在加载期拒绝。
#[test]
fn rejects_writable_battery_capability() {
    let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported");
    body.push_str(&mouse_caps("r").replace("battery = \"r\"", "battery = \"rw\""));
    let err = parse_one(&body).expect_err("电量写入不存在");
    assert!(err.contains("battery"), "{err}");
}

/// 键盘带驱动会渲染出一个改不了任何东西的 DPI 页面：数据层直接拒绝。
#[test]
fn rejects_keyboards_with_a_driver() {
    let body = format!(
        r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "K"
kind = "keyboard"
protocol = "hidpp"
layout = "none"
evidence = "imported"
source = "单元测试"

[device.limits]
dpi = [100, 26000]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
{}"#,
        mouse_caps("r")
    );
    let err = parse_one(&body).expect_err("键盘带驱动必须报错");
    assert!(err.contains("键盘"), "{err}");
}

/// 区间倒置、越界的取值范围在加载时就拦下，别等到界面画出负步进。
#[test]
fn rejects_invalid_limits() {
    let body = format!(
        r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
layout = "none"
evidence = "imported"
source = "单元测试"

[device.limits]
dpi = [26000, 100]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
{}"#,
        mouse_caps("r")
    );
    let err = parse_one(&body).expect_err("倒置区间必须报错");
    assert!(err.contains("dpi 区间非法"), "{err}");
}

/// persist_verified 必须是“写入并持久化”的条目：没有已验证布局时只能改
/// 运行态，数据文件不能自行开放写入。
#[test]
fn writable_profiles_must_reference_a_layout() {
    let body = format!(
        r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
layout = "none"
evidence = "persist_verified"
source = "单元测试"

[device.limits]
dpi = [100, 26000]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
{}"#,
        mouse_caps("rw")
    );
    let err = parse_one(&body).expect_err("可写条目没有布局必须报错");
    assert!(err.contains("persist_verified"), "{err}");
    assert!(err.contains("布局"), "{err}");
}

/// 能力不能由数据文件单方面开放写入：`imported` 条目写 "rw" 必须在
/// 加载期报错，否则界面会出现一个写了也不生效的控件。
#[test]
fn rejects_write_caps_without_writable_evidence() {
    let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported");
    body.push_str(&mouse_caps("rw"));
    let err = parse_one(&body).expect_err("只读证据 + rw 必须报错");
    assert!(err.contains("caps 声明了写入"), "{err}");
}

/// 反之，声称可写却没有任何可写能力，同样是数据错误。
#[test]
fn rejects_writable_evidence_without_write_caps() {
    let mut body = read_only_mouse_entry(0x1111, 0x2222, "persist_verified");
    body.push_str(&mouse_caps("r"));
    let err = parse_one(&body).expect_err("可写证据 + 全只读必须报错");
    assert!(err.contains("没有任何 \"rw\""), "{err}");
}

/// HID++ 布局是数据：坏偏移要在加载期指到具体字段，而不是等采集线程
/// 读到越界下标才 panic。
#[test]
fn rejects_inconsistent_hidpp_layout() {
    let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported");
    body.push_str(&mouse_caps("r"));
    body.push_str(
        r#"
[[hidpp_layout]]
name = "broken"
sector_len = 255
tail_read_at = 239
tail_overlap = 1
read_chunk = 16
write_chunk = 16
report_rate_at = 0
default_index_at = 1
dpi_at = 3
stages = 200
"#,
    );
    body = body.replace(
        "protocol = \"hidpp\"",
        "protocol = \"hidpp\"\nlayout = \"broken\"",
    );
    let err = parse_one(&body).expect_err("DPI 表越界必须报错");
    assert!(err.contains("DPI 表越界"), "{err}");
}

/// 没有 [device.caps] 的条目不能带 protocol：能力是运行期隐藏控件的依据。
#[test]
fn rejects_protocol_without_caps() {
    let body = r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
evidence = "imported"
source = "单元测试"

[device.limits]
dpi = [100, 26000]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
"#;
    let err = parse_one(body).expect_err("缺 caps 必须报错");
    assert!(err.contains("device.caps"), "{err}");
}

/// 追加合法的只读条目不应改变已有型号，也不该让解析或顺序校验失败。
#[test]
fn accepts_an_additional_valid_device() {
    let mut body = read_only_entry(0x1111, 0x2222);
    body.push_str(&read_only_entry(0x3333, 0x4444));
    let registry = parse_one(&body).expect("合法新增条目必须可解析");
    assert_eq!(registry.devices.len(), 2);
    assert_eq!(registry.devices[1].vid, 0x3333);
}

/// 键名拼错要被发现：否则 PR 里 `poleing_hz` 会被静默忽略，用户拿到
/// 一个没有回报率选项的型号。
#[test]
fn rejects_unknown_fields() {
    let body = r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "K"
kind = "keyboard"
evidence = "identified"
reason = "测试"
source = "单元测试"
writabel = true
"#;
    let err = parse_one(body).expect_err("未知字段必须报错");
    assert!(err.contains("unknown field"), "{err}");
}

/// 只读条目必须写原因：没有原因的空卡片比不列出来更让人困惑。
#[test]
fn rejects_read_only_entries_without_reason() {
    let body = r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "K"
kind = "keyboard"
evidence = "identified"
source = "单元测试"
"#;
    let err = parse_one(body).expect_err("只读条目缺 reason 必须报错");
    assert!(err.contains("reason"), "{err}");
}
