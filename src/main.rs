//! 串口调试工具：串口参数配置、收发监视（文本 / HEX）、定时发送、日志导出。
//!
//! `cargo run --release` 启动界面；`--selftest` 做无界面自检。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod console;
mod serial;
mod settings;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::console::{Console, LineEnding};
use crate::serial::{LinkEvent, PortConfig};
use crate::settings::Settings;

/// 启动阶段正在逐个尝试渲染后端，此时 panic 只写日志、不弹窗。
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

    let forced = match forced_renderer(&args) {
        Ok(r) => r,
        Err(msg) => {
            show_message("串口调试工具", &msg);
            std::process::exit(2);
        }
    };

    let order = backend_order(forced);
    let backend = order[0];
    let settings = Settings::load();

    match run_gui(settings, backend) {
        Ok(()) => {}
        Err(err) => {
            // 记下是哪个后端、因为什么失败，便于事后排查
            let _ = write_crash_log(&err);
            let next = fallback_backend(&order, std::env::var_os(RETRY_ENV).is_some());
            if let Some(next) = next {
                match restart_with_renderer(next) {
                    // 子进程接手窗口，父进程直接退出
                    Ok(()) => return,
                    Err(e) => {
                        let msg = startup_error(&format!(
                            "{err}\n\n自动切换到 {} 时无法启动新进程：{e}",
                            renderer_label(next)
                        ));
                        show_message("串口调试工具：无法启动界面", &msg);
                        std::process::exit(1);
                    }
                }
            }
            show_message("串口调试工具：无法启动界面", &startup_error(&err));
            std::process::exit(1);
        }
    }
}

/// 已经为“换后端”重启过一次的标记，防止来回重启。
const RETRY_ENV: &str = "SD_BACKEND_RETRY";

/// 仅调试构建：用 `SD_SIMULATE_FAIL=glow,wgpu` 模拟某个后端启动失败。
///
/// 存在的理由：真机上"wgpu 拿不到适配器"很难复现，而这段回退逻辑以前就是
/// 因为没法验证才写错的（同一进程重建事件循环必然失败）。
#[cfg(debug_assertions)]
fn simulated_failure(backend: eframe::Renderer) -> Option<String> {
    let spec = std::env::var("SD_SIMULATE_FAIL").ok()?;
    let name = renderer_arg(backend);
    spec.split(',')
        .any(|s| s.trim().eq_ignore_ascii_case(name))
        .then(|| format!("（调试模拟）{} 后端启动失败", renderer_label(backend)))
}

#[cfg(not(debug_assertions))]
fn simulated_failure(_backend: eframe::Renderer) -> Option<String> {
    None
}

/// 启动界面。`Err` 表示这个渲染后端没能起来。
///
/// 注意这里**只跑一个后端**：eframe 建窗口前会先建 winit 事件循环，而 winit 0.30
/// 的事件循环是进程级单例（`EVENT_LOOP_CREATED` 静态标志），第二次
/// `EventLoop::build()` 会直接返回 `RecreationAttempt`。
/// 所以在同一个进程里"wgpu 失败再试 glow"是注定失败的——换后端只能换进程，
/// 见 [`restart_with_renderer`]。
fn run_gui(settings: Settings, backend: eframe::Renderer) -> Result<(), String> {
    // 仅调试构建：可以用 SD_SIMULATE_FAIL=glow,wgpu 模拟后端失败，
    // 用来验证"换后端重启"这条路径（release 里这段代码不存在）。
    if let Some(err) = simulated_failure(backend) {
        return Err(err);
    }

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
        renderer: backend,
        centered: true,
        ..Default::default()
    };

    // 渲染后端初始化失败时，eframe 可能返回 Err，也可能直接 panic，两种都要算失败。
    let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let settings = settings.clone();
        eframe::run_native(
            "串口调试工具",
            options,
            Box::new(move |cc| Ok(Box::new(app::SerialApp::new(cc, settings)))),
        )
    }));

    match attempt {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("{} 后端启动失败: {e}", renderer_label(backend))),
        Err(_) => Err(format!("{} 后端启动时崩溃", renderer_label(backend))),
    }
}

/// 后端尝试顺序。
///
/// 默认先 OpenGL(glow)：它最不挑机器，老驱动、虚拟机、远程桌面基本都能用；
/// wgpu 依赖 DX12/Vulkan，在老显卡上拿不到适配器就会失败——正是这类机器
/// 需要回退。显式 `--renderer` 时只跑指定的那一个，尊重用户选择。
fn backend_order(forced: Option<eframe::Renderer>) -> Vec<eframe::Renderer> {
    match forced {
        Some(r) => vec![r],
        None => vec![eframe::Renderer::Glow, eframe::Renderer::Wgpu],
    }
}

/// 还该不该换下一个后端（已经重启过就不再折腾，避免无限循环）。
fn fallback_backend(order: &[eframe::Renderer], already_retried: bool) -> Option<eframe::Renderer> {
    if already_retried {
        return None;
    }
    order.get(1).copied()
}

/// 传给 `--renderer` 的参数值。
fn renderer_arg(renderer: eframe::Renderer) -> &'static str {
    match renderer {
        eframe::Renderer::Glow => "glow",
        eframe::Renderer::Wgpu => "wgpu",
    }
}

/// 给人看的后端名字。
fn renderer_label(renderer: eframe::Renderer) -> &'static str {
    match renderer {
        eframe::Renderer::Glow => "OpenGL (glow)",
        eframe::Renderer::Wgpu => "wgpu",
    }
}

/// 换后端重启自己：新进程带 `--renderer <next>` 和重试标记。
fn restart_with_renderer(next: eframe::Renderer) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cmd = std::process::Command::new(exe);
    cmd.args(restart_args(&args, next));
    cmd.env(RETRY_ENV, "1");
    cmd.spawn()?;
    Ok(())
}

/// 重启时的参数：去掉已有的 `--renderer X`，再追加新的。
fn restart_args(args: &[String], next: eframe::Renderer) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 2);
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--renderer" {
            i += 2; // 连同它的值一起丢掉
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out.push("--renderer".to_owned());
    out.push(renderer_arg(next).to_owned());
    out
}

/// 两个后端都失败时给用户看的说明。
fn startup_error(err: &str) -> String {
    format!(
        "{err}\n\n\
         已尝试自动切换到另一个渲染后端，仍然没能启动界面。\n\
         常见原因：显卡驱动过旧、虚拟机 / 远程桌面没有 GPU 加速、缺少 OpenGL 3.3。\n\
         可以手动指定后端再试：serial-debugger.exe --renderer glow（或 --renderer wgpu）。\n\
         \n诊断日志：{}",
        crash_log_path().display()
    )
}

/// 解析 `--renderer <wgpu|glow>` 或环境变量 `SD_RENDERER`。
fn forced_renderer(args: &[String]) -> Result<Option<eframe::Renderer>, String> {
    let from_args = args
        .iter()
        .position(|a| a == "--renderer")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let raw = from_args.or_else(|| std::env::var("SD_RENDERER").ok());
    let Some(raw) = raw else {
        return Ok(None);
    };
    match raw.to_ascii_lowercase().as_str() {
        "wgpu" => Ok(Some(eframe::Renderer::Wgpu)),
        "glow" | "opengl" | "gl" => Ok(Some(eframe::Renderer::Glow)),
        other => Err(format!(
            "未知的渲染后端 `{other}`，可选：wgpu、glow（或 opengl）"
        )),
    }
}

/// 崩溃日志位置：`%LOCALAPPDATA%\SerialDebugger\crash.log`，失败则退到临时目录。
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
    println!("  serial-debugger --renderer wgpu   强制用 wgpu 后端（默认先用 OpenGL/glow）");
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
                            LinkEvent::Sent { len, elapsed } => {
                                println!("  发送 {len} 字节，耗时 {} ms", elapsed.as_millis());
                            }
                            LinkEvent::SendFailed(e) => println!("  发送失败: {e}"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_arg_parsing() {
        let none: [String; 0] = [];
        assert_eq!(forced_renderer(&none).unwrap(), None);

        let glow = ["--renderer".to_owned(), "glow".to_owned()];
        assert_eq!(
            forced_renderer(&glow).unwrap(),
            Some(eframe::Renderer::Glow)
        );

        // 别名
        for alias in ["opengl", "GL"] {
            let a = ["--renderer".to_owned(), alias.to_owned()];
            assert_eq!(forced_renderer(&a).unwrap(), Some(eframe::Renderer::Glow));
        }

        let wgpu = ["--renderer".to_owned(), "wgpu".to_owned()];
        assert_eq!(
            forced_renderer(&wgpu).unwrap(),
            Some(eframe::Renderer::Wgpu)
        );

        // 未知后端要报错，而不是悄悄用默认值
        let bad = ["--renderer".to_owned(), "vulkan".to_owned()];
        assert!(forced_renderer(&bad).is_err());
    }

    /// 默认先用 OpenGL(glow)，再不济才是 wgpu —— 老显卡 / 虚拟机基本都是
    /// wgpu 拿不到适配器，所以把兼容性最好的那个放前面。
    #[test]
    fn default_order_puts_glow_first() {
        assert_eq!(
            backend_order(None),
            vec![eframe::Renderer::Glow, eframe::Renderer::Wgpu]
        );
    }

    /// 手动指定后端时只跑那一个，不偷偷换。
    #[test]
    fn forced_backend_is_not_replaced() {
        assert_eq!(
            backend_order(Some(eframe::Renderer::Wgpu)),
            vec![eframe::Renderer::Wgpu]
        );
        // 只有一个候选时没有可回退的
        let only = backend_order(Some(eframe::Renderer::Glow));
        assert_eq!(fallback_backend(&only, false), None);
    }

    /// 有备选就换；已经重启过一次就不再折腾，避免两个进程来回重启。
    #[test]
    fn fallback_restarts_at_most_once() {
        let order = backend_order(None);
        assert_eq!(
            fallback_backend(&order, false),
            Some(eframe::Renderer::Wgpu)
        );
        assert_eq!(fallback_backend(&order, true), None);
    }

    /// 重启时要把旧的 `--renderer X` 换掉，其它参数原样保留。
    #[test]
    fn restart_args_replace_renderer_flag() {
        let args = vec![
            "--renderer".to_owned(),
            "wgpu".to_owned(),
            "--foo".to_owned(),
        ];
        assert_eq!(
            restart_args(&args, eframe::Renderer::Glow),
            vec![
                "--foo".to_owned(),
                "--renderer".to_owned(),
                "glow".to_owned()
            ]
        );

        // 原本没带 --renderer 就直接追加
        let plain = vec!["--bar".to_owned()];
        assert_eq!(
            restart_args(&plain, eframe::Renderer::Wgpu),
            vec![
                "--bar".to_owned(),
                "--renderer".to_owned(),
                "wgpu".to_owned()
            ]
        );

        // 结尾残缺的 `--renderer` 不能变成越界 panic
        let dangling = vec!["--renderer".to_owned()];
        assert_eq!(
            restart_args(&dangling, eframe::Renderer::Glow),
            vec!["--renderer".to_owned(), "glow".to_owned()]
        );
    }

    /// 传回 `--renderer` 的值必须能被自己解析回来（否则重启会陷入死循环）。
    #[test]
    fn renderer_arg_roundtrips() {
        for renderer in [eframe::Renderer::Glow, eframe::Renderer::Wgpu] {
            let args = vec!["--renderer".to_owned(), renderer_arg(renderer).to_owned()];
            assert_eq!(forced_renderer(&args).unwrap(), Some(renderer));
        }
    }

    /// 最终错误信息要能指导用户，且带上日志路径。
    #[test]
    fn startup_error_is_actionable() {
        let msg = startup_error("OpenGL (glow) 后端启动失败: no context");
        assert!(msg.contains("no context"), "{msg}");
        assert!(msg.contains("--renderer glow"), "{msg}");
        assert!(msg.contains("crash.log"), "{msg}");
    }
}
