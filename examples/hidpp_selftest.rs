// 一次性硬件探针：直接拼 Win32 HID 调用，不进入产品路径；不逐块补 SAFETY 注释。
#![allow(clippy::undocumented_unsafe_blocks, unsafe_op_in_unsafe_fn)]

// 诊断工具：HID++（G304 + Lightspeed 接收器）写入自检。
//
// 与 `rapoo_selftest.rs` 同一套安全模式：先读基线，每次只改一个字段，
// 写入后重新读取核对，最后把基线整批写回并 flush。正常结束后设备上不会
// 留下改动；中途失败也会尝试还原，失败会明确告警。
//
// 覆盖：
//   1) 当前档 DPI +100 → 回读 → 还原
//   2) 切到相邻档 → 回读当前 DPI → 切回原档
//   3) 回报率换一档 → 回读 → 还原
//   4) 档位/回报率写回，板载默认档与运行态 DPI 分别恢复，再读一次与基线比对
//
// 运行前请退出 PeriphHub：两个程序共享接收器应答，会互相读到对方的报文。
//
//   cargo run --example hidpp_selftest

use periphhub::driver::{self, Cmd, Driver, Hidpp, Snapshot};
use periphhub::hid;

/// `WriteError` 是驱动层类型，自检只关心能否写成功和一句可读的原因。
fn apply(drv: &mut dyn Driver, cmd: Cmd, snap: &mut Snapshot) -> Result<(), String> {
    drv.apply(cmd, snap)
        .map(|_| ())
        .map_err(|e| e.message().to_string())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("自检失败：{e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let devices = hid::enumerate()?;
    let dev = devices
        .into_iter()
        .find(|d| d.vid == 0x046D && d.pid == 0xC53F && d.driver.is_some())
        .ok_or("没找到 Lightspeed 接收器（046D:C53F）")?;
    let spec = dev.driver.ok_or("接收器没有可用的驱动")?;
    let layout = match spec.protocol.layout() {
        driver::Layout::Hidpp(Some(layout)) => layout,
        driver::Layout::Hidpp(None) => return Err("该接收器的板载布局尚未验证".into()),
        driver::Layout::Rapoo(_) | driver::Layout::HidppRuntime(_) => {
            return Err("注册表里 046D:C53F 不是 HID++ 板载协议".into())
        }
    };
    let mut drv = Hidpp::open(&dev.path, Some(layout), spec.limits, spec.caps)?;

    let base = drv.snapshot()?;
    // 板载默认档与“当前运行档”不是一回事：物理按键切档后两者可以不同。
    // 自检必须按扇区里的默认档恢复，不能拿快照推断的活动档反写。
    let default_stage = drv
        .onboard_default()
        .ok_or("没读到板载默认档，无法保证还原基线")?;
    println!(
        "基线：{}({}) dpi={:?} active={} default={} polling={}Hz battery={:?}",
        dev.brand,
        dev.model,
        base.dpi,
        base.stage_active,
        default_stage,
        base.polling_hz,
        drv.battery()?
    );

    let exercise = exercise(&mut drv, &base);
    // 不管前面哪一步失败，都尝试把基线写回去；还原本身也要报告结果。
    let restore = restore(&mut drv, &base, default_stage);

    match (exercise, restore) {
        (Ok(()), Ok(())) => {
            println!("自检通过，设备已还原到基线");
            Ok(())
        }
        (Err(e), Ok(())) => Err(format!("{e}（已还原到基线）")),
        (Ok(()), Err(e)) => Err(format!("检查通过，但还原失败：{e}")),
        (Err(e), Err(r)) => Err(format!("{e}；还原也失败：{r}")),
    }
}

/// 逐项写入并回读。`snap` 用每次回读的结果更新，下一步写入基于设备现值。
fn exercise(drv: &mut dyn Driver, base: &Snapshot) -> Result<(), String> {
    let stage = base.stage_active as usize;
    let original = *base.dpi.get(stage).ok_or("基线里没有活动档的 DPI")?;
    let target = if original + 100 <= base.dpi_max {
        original + 100
    } else {
        original - 100
    };

    let mut snap = base.clone();
    apply(drv, Cmd::Dpi(stage as u8, target), &mut snap)?;
    snap = drv.snapshot()?;
    if snap.dpi.get(stage) != Some(&target) {
        return Err(format!(
            "DPI 写入后回读为 {:?}，期望 {target}",
            snap.dpi.get(stage)
        ));
    }
    println!("DPI 往返：{original} -> {target} 回读一致");

    // 先把这一档还原，后面的切档检查才和基线一致；也让设备尽快回到原值。
    apply(drv, Cmd::Dpi(stage as u8, original), &mut snap)?;
    snap = drv.snapshot()?;
    if snap.dpi.get(stage) != Some(&original) {
        return Err(format!(
            "DPI 还原后回读为 {:?}，期望 {original}",
            snap.dpi.get(stage)
        ));
    }

    if base.dpi.len() > 1 {
        let other = (stage + 1) % base.dpi.len();
        apply(drv, Cmd::Activate(other as u8), &mut snap)?;
        snap = drv.snapshot()?;
        let expected = base.dpi[other];
        if snap.dpi_current != Some(expected) {
            return Err(format!(
                "切档后当前 DPI 为 {:?}，期望 {expected}",
                snap.dpi_current
            ));
        }
        println!("切档：第 {} 档 -> {} DPI 回读一致", other + 1, expected);

        apply(drv, Cmd::Activate(stage as u8), &mut snap)?;
        snap = drv.snapshot()?;
        if snap.dpi_current != Some(original) {
            return Err(format!(
                "切回后当前 DPI 为 {:?}，期望 {original}",
                snap.dpi_current
            ));
        }
        println!("切回第 {} 档，当前 DPI 回读一致", stage + 1);
    }

    let alt_hz = if base.polling_hz == 1000 { 500 } else { 1000 };
    apply(drv, Cmd::Polling(alt_hz), &mut snap)?;
    snap = drv.snapshot()?;
    if snap.polling_hz != alt_hz {
        return Err(format!(
            "回报率写入后回读为 {}Hz，期望 {alt_hz}Hz",
            snap.polling_hz
        ));
    }
    println!("回报率：{} -> {}Hz 回读一致", base.polling_hz, alt_hz);
    Ok(())
}

/// 把基线分别写回：档位/回报率走扇区，板载默认档与运行态 DPI 单独恢复。
fn restore(drv: &mut Hidpp, base: &Snapshot, default_stage: u8) -> Result<(), String> {
    let mut snap = drv.snapshot()?;
    let mut cmds: Vec<Cmd> = base
        .dpi
        .iter()
        .enumerate()
        .map(|(i, v)| Cmd::Dpi(i as u8, *v))
        .collect();
    cmds.push(Cmd::Polling(base.polling_hz));
    drv.apply_batch(&cmds, &mut snap)
        .map_err(|e| e.message().to_string())?;
    // 上面的扇区写入会把自检期间切档留下的待落盘索引一起带进去，必须再按
    // 基线单独写回默认档；它不会改变运行态 DPI。
    drv.restore_onboard_default(default_stage)?;
    if let Some(live) = base.dpi_current {
        drv.restore_live_dpi(live)?;
    }
    drv.flush()?;

    let after = drv.snapshot()?;
    let mut wrong = Vec::new();
    if after.dpi != base.dpi {
        wrong.push(format!("dpi {:?} != {:?}", after.dpi, base.dpi));
    }
    if after.polling_hz != base.polling_hz {
        wrong.push(format!(
            "polling {} != {}",
            after.polling_hz, base.polling_hz
        ));
    }
    if drv.onboard_default() != Some(default_stage) {
        wrong.push(format!(
            "板载默认档 {:?} != {default_stage}",
            drv.onboard_default()
        ));
    }
    if after.dpi_current != base.dpi_current {
        wrong.push(format!(
            "运行态 DPI {:?} != {:?}",
            after.dpi_current, base.dpi_current
        ));
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(wrong.join("；"))
    }
}
