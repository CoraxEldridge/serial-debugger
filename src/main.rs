//! 串口调试工具：串口参数配置、收发监视（文本 / HEX）、定时发送、日志导出。
//!
//! `cargo run --release` 启动界面；`--selftest` 做无界面自检。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod console;
mod serial;
mod settings;
mod workspace;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::console::{Console, LineEnding};
use crate::serial::{LinkEvent, PortConfig};
use crate::settings::Settings;

/// 窗口初始化期间，此时 panic 只写日志、不弹窗。
///
/// 界面画出第一帧后由 [`mark_ui_alive`] 打开，之后的崩溃才会弹窗提示。
static PANIC_DIALOG_SUPPRESSED: AtomicBool = AtomicBool::new(true);

/// 界面已经真正跑起来（app 每帧调用一次，开销可忽略）。
pub(crate) fn mark_ui_alive() {
    PANIC_DIALOG_SUPPRESSED.store(false, Ordering::Relaxed);
}

fn main() {
    install_crash_handler();
    let args: Vec<String> = std::env::args().skip(1).collect();

    let wants_help = args.iter().any(|a| a == "-h" || a == "--help");
    let wants_selftest = args.iter().any(|a| a == "--selftest");

    // 命令行用法要先给自己弄到一个控制台，否则 println! 的输出会凭空消失。
    let console = if wants_help || wants_selftest {
        console_for_cli()
    } else {
        ConsoleState::Ready
    };

    if wants_help {
        print_help();
        wait_for_enter(console);
        return;
    }
    if wants_selftest {
        if console == ConsoleState::Unavailable {
            show_message(
                "串口调试工具",
                "无法打开控制台来显示自检结果。\n请在 cmd 或 PowerShell 里运行：\n\n\
                 serial-debugger.exe --selftest > selftest.txt",
            );
        }
        let code = selftest(&args);
        wait_for_enter(console);
        std::process::exit(code);
    }

    app::run(Settings::load());
}

fn crash_log_path() -> std::path::PathBuf {
    let dir = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .map(|p| p.join("SerialDebugger"))
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&dir);
    dir.join("crash.log")
}

fn write_crash_log(msg: &str) -> std::io::Result<()> {
    let path = crash_log_path();
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = format!("[{stamp}] {msg}\n");

    // 追加而不是覆盖：换后端重启时，两次失败的原因都要留下。
    // 文件长到 64 KB 就重建一次，避免长期使用后无限增长。
    let small = std::fs::metadata(&path)
        .map(|m| m.len() < 64 * 1024)
        .unwrap_or(false);
    if small {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        file.write_all(line.as_bytes())
    } else {
        std::fs::write(&path, line)
    }
}

/// 装一个 panic 钩子：release 版没有控制台，panic 默认静默退出，
/// 表现就是"双击没反应"。这里至少留下日志，并在界面已经起来后弹窗。
fn install_crash_handler() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "未知位置".to_owned());
        let payload = info.payload_as_str().unwrap_or("(非字符串 panic)");
        let msg = format!("程序崩溃: {payload}\n位置: {location}");

        let _ = write_crash_log(&msg);
        eprintln!("{msg}");

        if !PANIC_DIALOG_SUPPRESSED.load(Ordering::Relaxed) {
            show_message(
                "串口调试工具崩溃",
                &format!("{msg}\n\n日志：{}", crash_log_path().display()),
            );
        }
    }));
}

/// 弹一个系统消息框（Windows）；其它平台打到 stderr。
#[cfg(windows)]
fn show_message(title: &str, text: &str) {
    use std::os::windows::ffi::OsStrExt;

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(
            hwnd: *mut core::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            utype: u32,
        ) -> i32;
    }

    let caption = wide(title);
    let body = wide(text);
    // MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST
    const FLAGS: u32 = 0x0000_0010 | 0x0001_0000 | 0x0004_0000;
    unsafe {
        MessageBoxW(std::ptr::null_mut(), body.as_ptr(), caption.as_ptr(), FLAGS);
    }
}

#[cfg(not(windows))]
fn show_message(title: &str, text: &str) {
    eprintln!("{title}: {text}");
}

/// 命令行用法下，标准输出的可用状态。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConsoleState {
    /// 已经能输出（stdout 被重定向，或进程本来就有控制台）。
    Ready,
    /// 我们自己弹了一个控制台窗口：退出前必须停一下，否则窗口一闪就没。
    Created,
    /// 实在拿不到输出通道。
    Unavailable,
}

/// 让 `--selftest` / `--help` 的输出真的能被看见。
///
/// release 版是 GUI 子系统（`windows_subsystem = "windows"`），Windows **不会**
/// 给它控制台。此时 `println!` 写到一个不可用的句柄上、直接被丢弃，
/// 于是从 cmd / PowerShell 里运行看起来就是"完全没有输出"；
/// 只有把 stdout 重定向到文件或管道时才正常（这也是它以前"能用"的原因）。
///
/// 这里分三种情况处理：重定向优先（不抢）；否则接管父进程的控制台；
/// 再不行就自己开一个控制台窗口。
#[cfg(windows)]
fn console_for_cli() -> ConsoleState {
    use std::ptr;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut core::ffi::c_void;
        fn SetStdHandle(which: u32, handle: *mut core::ffi::c_void) -> i32;
        fn GetFileType(handle: *mut core::ffi::c_void) -> u32;
        fn GetConsoleWindow() -> *mut core::ffi::c_void;
        fn AttachConsole(process_id: u32) -> i32;
        fn AllocConsole() -> i32;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut core::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
    }

    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
    const FILE_TYPE_DISK: u32 = 1;
    const FILE_TYPE_PIPE: u32 = 3;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_WRITE: u32 = 2;
    const OPEN_EXISTING: u32 = 3;
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;

    unsafe {
        // 已经被重定向到文件 / 管道：尊重重定向，别往控制台上抢
        let current = GetStdHandle(STD_OUTPUT_HANDLE);
        if !current.is_null() {
            let kind = GetFileType(current);
            if kind == FILE_TYPE_DISK || kind == FILE_TYPE_PIPE {
                return ConsoleState::Ready;
            }
        }

        let mut created = false;
        if GetConsoleWindow().is_null() && AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            if AllocConsole() == 0 {
                return ConsoleState::Unavailable;
            }
            created = true;
        }

        // 把 std 句柄接到控制台上。Rust 的 println! 是首次使用时懒取
        // GetStdHandle 的，所以在这里设置之后就都写得进来了。
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let out = CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null_mut(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        );
        // INVALID_HANDLE_VALUE 是 -1
        if out != usize::MAX as *mut core::ffi::c_void {
            SetStdHandle(STD_OUTPUT_HANDLE, out);
            SetStdHandle(STD_ERROR_HANDLE, out);
        }

        if created {
            let name: Vec<u16> = "CONIN$\0".encode_utf16().collect();
            let input = CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null_mut(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            );
            if input != usize::MAX as *mut core::ffi::c_void {
                SetStdHandle(STD_INPUT_HANDLE, input);
            }
        }

        if created {
            ConsoleState::Created
        } else {
            ConsoleState::Ready
        }
    }
}

#[cfg(not(windows))]
fn console_for_cli() -> ConsoleState {
    ConsoleState::Ready
}

/// 自建控制台时停一下，否则用户来不及看输出（双击运行尤其明显）。
fn wait_for_enter(state: ConsoleState) {
    if state == ConsoleState::Created {
        println!();
        println!("按回车键退出…");
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }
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
    println!("  发送键见设置        Ctrl+L  清空监视区");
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
    check!("按行拆分", view.rows.len() == 2);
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
                            LinkEvent::Data(d) => received.extend_from_slice(&d),
                            LinkEvent::ReadError(e) => println!("  读错误: {e}"),
                            LinkEvent::Sent { len, elapsed, .. } => {
                                println!("  发送 {len} 字节，耗时 {} ms", elapsed.as_millis());
                            }
                            LinkEvent::SendFailed(e, _) => println!("  发送失败: {e}"),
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
