use std::sync::Arc;

use crate::devices::{Cmd, DeviceId, DeviceInfo, Snapshot};
use crate::driver::{Caps, DeviceType, Limits};
use crate::hid::ConnectionType;

pub struct DemoDevice {
    pub info: DeviceInfo,
    pub snap: Snapshot,
    pub battery: Option<u8>,
}

/// 演示数据借用 VT1 Pro 的取值范围：演示模式只关心界面形态，这份范围与实际
/// 型号一致就够了，不必再维护第二份常量。
fn vt1_limits() -> Limits {
    crate::driver::profile(0x24AE, 0x1214)
        .and_then(|p| p.driver)
        .expect("VT1 Pro 注册项必须带驱动")
        .limits
}

fn info(n: u8, brand: &str, model: &str, connection: ConnectionType) -> DeviceInfo {
    DeviceInfo {
        id: DeviceId(Arc::from(format!("demo-{n}").as_str())),
        brand: brand.to_string(),
        model: model.to_string(),
        unit_id: None,
        kind: DeviceType::Mouse,
        connection,
        has_config: true,
        writable: true,
        policy_writable: true,
        // 演示设备表现的是"已完成真机验收"的状态，不加持久化提示。
        evidence: Some(crate::driver::Verification::PersistVerified),
        limits: vt1_limits(),
        reason: None,
    }
}

/// 演示数据的快照构造器：字段一一并列比拆成嵌套结构更接近 Snapshot 本身的
/// 形状，参数多是有意的。
#[allow(clippy::too_many_arguments)]
fn snapshot(
    dpi: &[u16],
    active: u8,
    polling_hz: u16,
    lod: u8,
    motion: bool,
    line_corr: bool,
    wave_corr: bool,
    debounce: (u8, u8),
    sleep_min: u8,
) -> Snapshot {
    Snapshot {
        model: String::new(),
        unit_id: None,
        caps: Caps::MOUSE_FULL,
        polling_hz,
        polling_rates: Vec::new(),
        lod,
        motion,
        stage_count: dpi.len() as u8,
        stage_active: active,
        dpi_current: dpi.get(active as usize).copied(),
        dpi: dpi.to_vec(),
        dpi_min: vt1_limits().dpi.0,
        dpi_max: vt1_limits().dpi.1,
        dpi_step: 0,
        dpi_values: Vec::new(),
        debounce_press: debounce.0,
        debounce_release: debounce.1,
        sleep_min,
        line_corr,
        wave_corr,
        save_error: None,
    }
}

pub fn devices() -> Vec<DemoDevice> {
    vec![
        DemoDevice {
            info: info(1, "Rapoo", "VT1 Pro", ConnectionType::Wireless24G),
            snap: snapshot(
                &[400, 800, 1200, 1600, 3200, 6400, 26000],
                3,
                1000,
                2,
                true,
                false,
                false,
                (8, 8),
                10,
            ),
            battery: Some(86),
        },
        DemoDevice {
            info: info(2, "Rapoo", "VT3 Pro", ConnectionType::Bluetooth),
            snap: snapshot(
                &[800, 1600, 3200],
                1,
                250,
                2,
                true,
                false,
                false,
                (8, 8),
                15,
            ),
            battery: Some(34),
        },
        DemoDevice {
            info: info(3, "Rapoo", "VT9 Pro", ConnectionType::Wired),
            snap: snapshot(
                &[400, 800, 1600, 3200, 6400, 26000],
                2,
                1000,
                1,
                true,
                false,
                false,
                (4, 4),
                30,
            ),
            battery: None,
        },
        DemoDevice {
            info: info(4, "Rapoo", "VT1 Pro Max", ConnectionType::Wireless24G),
            snap: snapshot(
                &[400, 800, 1600, 3200, 6400, 26000],
                4,
                1000,
                2,
                false,
                true,
                false,
                (16, 16),
                10,
            ),
            battery: Some(12),
        },
    ]
}

pub fn apply(s: &mut Snapshot, cmd: Cmd) {
    match cmd {
        Cmd::Refresh => {}
        Cmd::Polling(hz) => s.polling_hz = hz,
        Cmd::Motion(v) => s.motion = v,
        Cmd::Line(v) => s.line_corr = v,
        Cmd::Wave(v) => s.wave_corr = v,
        Cmd::Debounce(v, press) => {
            if press {
                s.debounce_press = v;
            } else {
                s.debounce_release = v;
            }
        }
        Cmd::Sleep(m) => s.sleep_min = m,
        Cmd::Lod(v) => s.lod = v,
        Cmd::Activate(i) => s.stage_active = i.min(s.stage_count.saturating_sub(1)),
        Cmd::Dpi(stage, v) => {
            if let Some(d) = s.dpi.get_mut(stage as usize) {
                *d = v;
            }
        }
    }
    // 演示设备没有独立的运行态读数，当前 DPI 只能由活动档推导。
    // 不同步的话，切档或改当前档后 `current_dpi()` 仍返回初始化时的旧值。
    s.dpi_current = s.dpi.get(s.stage_active as usize).copied();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_snapshot_tracks_the_active_stage() {
        let mut device = devices().remove(0);
        assert_eq!(device.snap.current_dpi(), Some(1600));

        apply(&mut device.snap, Cmd::Activate(1));
        assert_eq!(device.snap.current_dpi(), Some(800), "切档后表头要换值");

        apply(&mut device.snap, Cmd::Dpi(1, 900));
        assert_eq!(device.snap.current_dpi(), Some(900), "改当前档要立刻生效");

        apply(&mut device.snap, Cmd::Dpi(3, 1700));
        assert_eq!(
            device.snap.current_dpi(),
            Some(900),
            "改非活动档不能改动运行态读数"
        );
    }
}
