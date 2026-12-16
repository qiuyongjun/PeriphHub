//! HID++ 运行态参数解析；不涉及板载档位和扇区写入。
//!
//! 协议参考 libratbag f77322f9c8fa3d6ef27685628a5bed8080954ac9。
//! 上游来源与 MIT 声明见 docs/third-party-notices.md。

use crate::driver::ReadFailure;

/// 精确型号的运行态通信策略，和板载布局分别声明。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HidppRuntime {
    pub name_contains: &'static str,
    pub device_index: u8,
}

impl HidppRuntime {
    /// 空的型号条件不能作为允许访问设备的依据。
    pub fn supports_name(&self, name: &str) -> bool {
        let expected = self.name_contains.trim();
        !expected.is_empty()
            && name
                .to_ascii_lowercase()
                .contains(&expected.to_ascii_lowercase())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DpiRange {
    pub min: u16,
    pub max: u16,
    pub step: Option<u16>,
    pub values: Vec<u16>,
}

impl DpiRange {
    /// 当前值与默认值共用长报告；短报告不足以证明这次应答完整。
    pub(crate) fn parse_current(&self, reply: &[u8], sensor: u8) -> Result<u16, ReadFailure> {
        let data = payload(reply, 2)?;
        if reply[0] != 0x11 || data[0] != sensor {
            return Err(failed("当前 DPI 应答的长度或传感器索引不匹配"));
        }
        let dpi = u16::from_be_bytes([data[1], data[2]]);
        if !self.contains(dpi) {
            return Err(failed("当前 DPI 不符合设备声明的范围或步进"));
        }
        Ok(dpi)
    }

    /// 解析传感器回显与 BE16 列表，缺终止或范围不明确时拒绝猜测。
    pub(crate) fn parse(reply: &[u8], sensor: u8) -> Result<Self, ReadFailure> {
        let data = payload(reply, 1)?;
        if reply[0] != 0x11 || data[0] != sensor {
            return Err(failed("DPI 范围应答的长度或传感器索引不匹配"));
        }
        let mut values = Vec::new();
        let mut step = None;
        let mut terminated = false;
        for pair in data[1..].chunks_exact(2) {
            let value = u16::from_be_bytes([pair[0], pair[1]]);
            if value == 0 {
                terminated = true;
                break;
            }
            if value >= 0xE000 {
                if value == 0xE000 || step.is_some() {
                    return Err(failed("DPI 步进标记无效或重复"));
                }
                step = Some(value - 0xE000);
            } else {
                if values.last().is_some_and(|&previous| value <= previous) {
                    return Err(failed("DPI 列表必须递增且不能重复"));
                }
                values.push(value);
            }
        }
        if !terminated || values.is_empty() {
            return Err(failed("DPI 范围应答缺少有效列表或终止标记"));
        }
        Ok(Self {
            min: values[0],
            max: values[values.len() - 1],
            step,
            values,
        })
    }

    /// 无步进时只允许声明的离散值，有步进时从最小值开始计数。
    pub(crate) fn contains(&self, dpi: u16) -> bool {
        if dpi < self.min || dpi > self.max {
            return false;
        }
        match self.step {
            Some(step) if step > 0 => (dpi - self.min).is_multiple_of(step),
            Some(_) => false,
            None => self.values.contains(&dpi),
        }
    }
}

/// 传感器数量可以为零，调用方据此关闭 DPI 能力。
pub(crate) fn parse_sensor_count(reply: &[u8]) -> Result<u8, ReadFailure> {
    Ok(payload(reply, 0)?[0])
}

/// 位图的第 N 位对应 N+1 毫秒，只返回能够精确表示的整数 Hz。
pub(crate) fn parse_report_rates(reply: &[u8]) -> Result<Vec<u16>, ReadFailure> {
    let mask = payload(reply, 0)?[0];
    let mut rates = Vec::new();
    for ms in 1..=8u16 {
        if mask & (1u8 << (ms - 1)) != 0 && 1000u16.is_multiple_of(ms) {
            rates.push(1000 / ms);
        }
    }
    if rates.is_empty() {
        return Err(failed("回报率位图没有可精确表示的支持项"));
    }
    rates.sort_unstable();
    Ok(rates)
}

/// 当前间隔必须能精确转换且已在设备支持列表中，不能近似到其他档位。
pub(crate) fn parse_current_report_rate(
    reply: &[u8],
    supported: &[u16],
) -> Result<u16, ReadFailure> {
    let ms = payload(reply, 1)?[0] as u16;
    if ms == 0 || ms > 8 || !1000u16.is_multiple_of(ms) {
        return Err(failed("当前回报率间隔无法精确编码为支持的 Hz"));
    }
    let hz = 1000 / ms;
    if !supported.contains(&hz) {
        return Err(failed("当前回报率不在设备声明的支持列表中"));
    }
    Ok(hz)
}

/// 请求关联由传输层校验，此处再检查完整报告与功能号，防止解析错帧。
fn payload(reply: &[u8], function: u8) -> Result<&[u8], ReadFailure> {
    let valid_length = matches!(
        (reply.first(), reply.len()),
        (Some(0x10), 7) | (Some(0x11), 20)
    );
    if !valid_length || reply[2] == 0 || reply[2] == 0xFF || reply[3] >> 4 != function {
        return Err(failed("HID++ 运行态应答格式或功能号不匹配"));
    }
    Ok(&reply[4..])
}

/// 统一将不完整或不可信的协议数据上报为读取失败。
fn failed(message: &str) -> ReadFailure {
    ReadFailure::Failed(message.into())
}

#[cfg(test)]
mod tests {
    use super::{parse_current_report_rate, parse_report_rates, parse_sensor_count, DpiRange};

    /// 构造长应答，测试数据不表示已完成真机验证。
    fn reply(function: u8, data: &[u8]) -> [u8; 20] {
        let mut frame = [0u8; 20];
        frame[..4].copy_from_slice(&[0x11, 1, 2, function << 4 | 1]);
        frame[4..4 + data.len()].copy_from_slice(data);
        frame
    }

    /// 步进以最小值为基准；没有步进时不允许范围内的任意值。
    #[test]
    fn dpi_values_follow_the_declared_step_or_discrete_list() {
        let range = DpiRange::parse(&reply(1, &[0, 0, 100, 0xE0, 50, 0x64, 0, 0, 0]), 0).unwrap();
        assert_eq!((range.min, range.max, range.step), (100, 25600, Some(50)));
        assert!(range.contains(150));
        assert!(!range.contains(125));
        assert!(!range.contains(25650));

        let range = DpiRange::parse(&reply(1, &[0, 0, 100, 3, 32, 0, 0]), 0).unwrap();
        assert_eq!(range.values, [100, 800]);
        assert!(range.contains(800));
        assert!(!range.contains(400));
    }

    /// 错索引、零步进、重复标记、乱序和未终止的数据都不能生成可写范围。
    #[test]
    fn malformed_dpi_ranges_are_rejected() {
        for data in [
            vec![1, 0, 100, 0, 0],
            vec![0, 0, 100, 0xE0, 0, 0, 0],
            vec![0, 0, 100, 0xE0, 50, 0xE0, 50, 0, 0],
            vec![0, 3, 32, 0, 100, 0, 0],
            vec![0, 0, 100, 0, 100, 0, 0],
            vec![0; 16],
            vec![0, 0, 100, 0, 200, 1, 44, 1, 144, 1, 244, 2, 88, 2, 188, 0],
        ] {
            assert!(DpiRange::parse(&reply(1, &data), 0).is_err(), "{data:?}");
        }
    }

    /// 数量零有效；截断报告和其他功能应答不能当作传感器数量。
    #[test]
    fn sensor_count_requires_a_complete_matching_report() {
        assert_eq!(parse_sensor_count(&reply(0, &[0])).unwrap(), 0);
        assert_eq!(parse_sensor_count(&reply(0, &[2])).unwrap(), 2);
        assert_eq!(parse_sensor_count(&[0x10, 1, 2, 1, 1, 0, 0]).unwrap(), 1);
        assert!(parse_sensor_count(&reply(1, &[1])).is_err());
        assert!(parse_sensor_count(&reply(0, &[1])[..5]).is_err());
        assert!(parse_sensor_count(&[]).is_err());
    }

    /// 当前值不能来自错误报告、其他传感器或不符合声明的数值。
    #[test]
    fn current_dpi_requires_the_complete_sensor_report() {
        let range = DpiRange::parse(&reply(1, &[0, 0, 100, 0xE0, 50, 0x64, 0, 0, 0]), 0).unwrap();
        assert_eq!(
            range
                .parse_current(&reply(2, &[0, 3, 32, 1, 144]), 0)
                .unwrap(),
            800
        );
        assert!(range
            .parse_current(&reply(2, &[1, 3, 32, 1, 144]), 0)
            .is_err());
        assert!(range
            .parse_current(&reply(2, &[0, 3, 33, 1, 144]), 0)
            .is_err());
        assert!(range
            .parse_current(&[0x10, 1, 2, 0x21, 0, 3, 32], 0)
            .is_err());
        let mut wrong_report = reply(2, &[0, 3, 32, 1, 144]);
        wrong_report[0] = 0;
        assert!(range.parse_current(&wrong_report, 0).is_err());
    }

    /// 主流位图精确映射；3ms 不近似，未声明的间隔不能冒称已支持。
    #[test]
    fn report_rates_are_exact_and_must_be_declared() {
        let rates = parse_report_rates(&reply(0, &[0x8B])).unwrap();
        assert_eq!(rates, [125, 250, 500, 1000]);
        assert_eq!(
            parse_current_report_rate(&reply(1, &[4]), &rates).unwrap(),
            250
        );
        assert!(parse_current_report_rate(&reply(1, &[3]), &rates).is_err());
        assert!(parse_current_report_rate(&reply(1, &[0]), &rates).is_err());
        assert!(parse_current_report_rate(&reply(1, &[2]), &[1000]).is_err());
        assert!(parse_report_rates(&reply(0, &[0])).is_err());
        assert!(parse_report_rates(&reply(0, &[0x04])).is_err());

        let rates = parse_report_rates(&reply(0, &[0x10])).unwrap();
        assert_eq!(rates, [200]);
        assert_eq!(
            parse_current_report_rate(&reply(1, &[5]), &rates).unwrap(),
            200
        );
    }
}
