//! 串口调试工具：串口参数配置、收发监视（文本 / HEX）、定时发送、日志导出。
//!
//! `cargo run --release` 启动界面；`--selftest` 做无界面自检。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod console;
mod serial;
mod settings;

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::console::{Console, LineEnding};
use crate::serial::{PortConfig, RxEvent};
use crate::settings::Settings;

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return Ok(());
    }
    if args.iter().any(|a| a == "--selftest") {
        std::process::exit(selftest(&args));
    }

    let settings = Settings::load();
    // 限制在合理范围内，避免上次最大化退出后恢复出一个超屏窗口。
    let size = settings
        .window_size
        .map(|[w, h]| [w.clamp(900.0, 4096.0), h.clamp(560.0, 2400.0)])
        .unwrap_or([1200.0, 800.0]);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(size)
            .with_min_inner_size([900.0, 560.0])
            .with_title("串口调试工具"),
        centered: true,
        ..Default::default()
    };

    eframe::run_native(
        "串口调试工具",
        options,
        Box::new(move |cc| Ok(Box::new(app::SerialApp::new(cc, settings)))),
    )
}

fn print_help() {
    println!("串口调试工具 (serial-debugger)");
    println!();
    println!("用法:");
    println!("  serial-debugger              启动图形界面");
    println!("  serial-debugger --selftest   无界面自检（格式化 / 端口枚举）");
    println!("  serial-debugger --selftest --port COM3   额外做收发回环测试");
    println!("  serial-debugger --help       显示本帮助");
    println!();
    println!("界面快捷键:");
    println!("  Ctrl+Enter  发送        Ctrl+L  清空监视区");
    println!("  Ctrl+O      打开/关闭   Ctrl+P  暂停/继续显示");
}

/// 无界面自检：验证纯逻辑与（可选的）串口收发。
fn selftest(args: &[String]) -> i32 {
    println!("=== 串口调试工具自检 ===");

    let mut failures = 0usize;
    macro_rules! check {
        ($name:expr, $ok:expr $(,)?) => {{
            let ok: bool = $ok;
            println!("[{}] {}", if ok { "通过" } else { "失败" }, $name);
            if !ok {
                failures += 1;
            }
        }};
    }

    check!(
        "HEX 格式化",
        console::format_hex(&[0x41, 0x0d, 0x0a]) == "41 0D 0A",
    );
    check!(
        "HEX 解析",
        console::parse_hex("0x41, 0D 0A").ok() == Some(vec![0x41, 0x0d, 0x0a]),
    );
    check!("文本格式化", console::format_text(b"OK\r\n") == "OK··");

    let mut view = Console::default();
    view.push_rx_at(b"line1\r\nline2\r\n", "00:00:00.000");
    check!("按行拆分", view.entries.len() == 2);
    view.push_tx_at(b"ping", "00:00:00.001");
    check!("日志导出", view.export_log().contains("|ping|"));

    match serial::list_ports() {
        Ok(ports) => {
            println!("发现 {} 个串口:", ports.len());
            for p in &ports {
                println!("  {:<8} {}", p.name, p.detail);
            }
            check!("串口枚举", true);
        }
        Err(e) => {
            println!("串口枚举失败: {e}");
            check!("串口枚举", false);
        }
    }

    // 可选：打开真实串口做一次写入 + 限时读取（回环线或对端会收到）。
    let port = args
        .iter()
        .position(|a| a == "--port")
        .and_then(|i| args.get(i + 1))
        .cloned();
    if let Some(path) = port {
        let cfg = PortConfig {
            path,
            baud: 115200,
            ..PortConfig::default()
        };
        println!("尝试打开 {} …", cfg.summary());
        let mut link = serial::SerialLink::default();
        let waker: serial::Waker = Arc::new(|| {});
        match link.open(&cfg, waker) {
            Ok(()) => {
                check!("打开串口", true);
                let payload = b"serial-debugger selftest\r\n";
                match link.write(payload) {
                    Ok(()) => check!("写入串口", true),
                    Err(e) => {
                        println!("  {e}");
                        check!("写入串口", false);
                    }
                }
                let deadline = Instant::now() + Duration::from_millis(800);
                let mut received: Vec<u8> = Vec::new();
                while Instant::now() < deadline {
                    for ev in link.poll(64) {
                        match ev {
                            RxEvent::Data(d) => received.extend_from_slice(&d),
                            RxEvent::Error(e) => println!("  读错误: {e}"),
                        }
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if received.is_empty() {
                    println!("  800ms 内未收到数据（若未做回环接线，这是正常的）");
                } else {
                    println!(
                        "  收到 {} 字节: {}",
                        received.len(),
                        console::format_hex(&received)
                    );
                    check!("读取串口", true);
                }
                link.close();
                check!("关闭串口", !link.is_open());
            }
            Err(e) => {
                println!("  {e}");
                check!("打开串口", false);
            }
        }
    }

    // 换行枚举与格式化的小校验
    check!(
        "换行选项",
        LineEnding::CrLf.bytes() == b"\r\n" && LineEnding::None.bytes().is_empty(),
    );

    if failures == 0 {
        println!("\n全部检查通过。");
        0
    } else {
        println!("\n{failures} 项检查失败。");
        1
    }
}
