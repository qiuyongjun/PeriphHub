//! PeriphHubDiagnose：只读诊断 CLI。
//!
//! ```text
//! PeriphHubDiagnose list    [--json] [--output report.json]
//! PeriphHubDiagnose inspect --device N [--json] [--output report.json]
//! ```
//!
//! * `list` 只枚举 HID 元数据，不打开厂商通道；
//! * `inspect` 对注册表里已知协议的设备做白名单读取，不写、不保存；
//! * 不需要管理员权限、不联网，报告写到指定的本地文件。
//!
//! 退出码：0 成功，1 运行失败，2 用法错误。

use std::process::ExitCode;

use periphhub::diagnose::{self, Report};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Usage(msg)) => {
            eprintln!("{msg}");
            eprintln!();
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Err(CliError::Failed(msg)) => {
            eprintln!("错误：{msg}");
            ExitCode::FAILURE
        }
    }
}

const USAGE: &str = "\
用法：
  PeriphHubDiagnose list    [--json] [--output PATH]
  PeriphHubDiagnose inspect --device N [--json] [--output PATH]

  list     只读枚举设备身份，不发送厂商命令
  inspect  对指定会话（list 里的编号）做白名单只读查询
  --json   输出 JSON 报告
  --output 把 JSON 报告写到本地文件
  --help   显示这段帮助

inspect 查询期间会占用设备访问锁：请先退出 PeriphHub 主程序，也不要
同时运行多个 inspect，避免两个进程把请求交错到同一台设备上。";

enum CliError {
    Usage(String),
    Failed(String),
}

enum Command {
    Help,
    List(Options),
    Inspect(u32, Options),
}

struct Options {
    json: bool,
    output: Option<std::path::PathBuf>,
}

fn run(args: &[String]) -> Result<(), CliError> {
    match parse(args)? {
        Command::Help => {
            println!("{USAGE}");
            Ok(())
        }
        Command::List(opts) => {
            let report = diagnose::metadata_report().map_err(CliError::Failed)?;
            emit(&report, &opts, human_list)
        }
        Command::Inspect(session, opts) => {
            let report = diagnose::inspect_report(session).map_err(CliError::Failed)?;
            // 先完整输出报告，再按 failed 项返回非零；unknown 不算失败。
            let failed = report.devices.iter().any(|dev| {
                dev.reads
                    .as_deref()
                    .is_some_and(|reads| reads.iter().any(|read| read.status == "failed"))
            });
            emit(&report, &opts, human_inspect)?;
            if failed {
                return Err(CliError::Failed("只读查询存在失败项，详见上方报告".into()));
            }
            Ok(())
        }
    }
}

fn parse(args: &[String]) -> Result<Command, CliError> {
    let Some((command, rest)) = args.split_first() else {
        return Err(CliError::Usage("缺少子命令".into()));
    };
    if matches!(command.as_str(), "-h" | "--help") {
        return Ok(Command::Help);
    }
    let mut json = false;
    let mut output = None;
    let mut device: Option<u32> = None;

    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--json" => json = true,
            "--output" => {
                i += 1;
                let path = rest
                    .get(i)
                    .ok_or_else(|| CliError::Usage("--output 缺少路径".into()))?;
                output = Some(path.into());
            }
            "--device" => {
                i += 1;
                let raw = rest
                    .get(i)
                    .ok_or_else(|| CliError::Usage("--device 缺少编号".into()))?;
                let n: u32 = raw
                    .parse()
                    .map_err(|_| CliError::Usage(format!("--device 需要正整数，收到 {raw}")))?;
                if n == 0 {
                    return Err(CliError::Usage("--device 从 1 开始".into()));
                }
                device = Some(n);
            }
            "-h" | "--help" => return Ok(Command::Help),
            other => {
                return Err(CliError::Usage(format!("未知参数：{other}")));
            }
        }
        i += 1;
    }

    let opts = Options { json, output };
    match command.as_str() {
        "list" => {
            if device.is_some() {
                return Err(CliError::Usage("list 不接受 --device".into()));
            }
            Ok(Command::List(opts))
        }
        "inspect" => {
            let session =
                device.ok_or_else(|| CliError::Usage("inspect 需要 --device N".into()))?;
            Ok(Command::Inspect(session, opts))
        }
        other => Err(CliError::Usage(format!("未知子命令：{other}"))),
    }
}

fn emit(report: &Report, opts: &Options, human: fn(&Report) -> String) -> Result<(), CliError> {
    let json = diagnose::to_json(report).map_err(CliError::Failed)?;
    if let Some(path) = &opts.output {
        std::fs::write(path, &json)
            .map_err(|e| CliError::Failed(format!("写入 {} 失败：{e}", path.display())))?;
        println!("报告已写入：{}", path.display());
        return Ok(());
    }
    if opts.json {
        println!("{json}");
    } else {
        print!("{}", human(report));
    }
    Ok(())
}

fn human_list(report: &Report) -> String {
    let mut out = format!(
        "PeriphHub {} · {} {} · {} 台设备\n",
        report.app_version,
        report.os.family,
        report.os.version.as_deref().unwrap_or("版本未知"),
        report.devices.len()
    );
    for dev in &report.devices {
        let access = if dev.writable {
            "可配置"
        } else if dev.fallback.is_some() {
            "只读/未验证"
        } else {
            "只读/未适配"
        };
        let matched = dev
            .profile
            .as_ref()
            .map(|p| format!(" · {} {} ({})", p.brand, p.model, p.evidence))
            .unwrap_or_default();
        out.push_str(&format!(
            "{}. {:04X}:{:04X} {} {} [{}] {}{}\n",
            dev.session,
            u16::from_str_radix(&dev.vid, 16).unwrap_or(0),
            u16::from_str_radix(&dev.pid, 16).unwrap_or(0),
            dev.brand,
            dev.model,
            dev.connection,
            access,
            matched
        ));
    }
    out
}

fn human_inspect(report: &Report) -> String {
    let Some(dev) = report.devices.first() else {
        return "没有设备可显示\n".into();
    };
    let mut out = format!(
        "会话 {}: {:04X}:{:04X} {} {} [{}]\n",
        dev.session,
        u16::from_str_radix(&dev.vid, 16).unwrap_or(0),
        u16::from_str_radix(&dev.pid, 16).unwrap_or(0),
        dev.brand,
        dev.model,
        dev.connection
    );
    if let Some(profile) = &dev.profile {
        out.push_str(&format!(
            "  注册项：{} {} · 证据 {}\n",
            profile.brand, profile.model, profile.evidence
        ));
    }
    if let Some(fallback) = &dev.fallback {
        out.push_str(&format!(
            "  回退通道：{} · 证据 {}\n",
            fallback.protocol, fallback.evidence
        ));
    }
    if let Some(trace) = &dev.trace {
        let dropped = if trace.dropped > 0 {
            format!("（容量上限，已丢弃最早的 {} 帧）", trace.dropped)
        } else {
            String::new()
        };
        out.push_str(&format!("  原始报文：{} 帧{dropped}\n", trace.frames.len()));
    }
    for read in dev.reads.as_deref().unwrap_or_default() {
        let detail = match (&read.value, &read.error) {
            (Some(value), _) => value.to_string(),
            (None, Some(err)) => err.clone(),
            (None, None) => String::new(),
        };
        out.push_str(&format!(
            "  {:<18} {:<10} {}\n",
            read.field, read.status, detail
        ));
    }
    out
}
