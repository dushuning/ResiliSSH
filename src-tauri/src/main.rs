//! 唯一的可执行文件，两种用法：
//! - 作为应用启动（双击、`open -a ResiliSSH`）：打开图形界面；
//! - 以 `resiliss` 这个名字被调用（安装包里的 `Contents/MacOS/resiliss` 是指向本文件的链接）：
//!   运行命令行工具。
//!
//! 以前安装包里有两个独立的可执行文件，各自带着一整份 SSH 和加密库，体积几乎翻倍。
//! 合成一个之后这部分只存在一份；两种用法本来就共用同一套传输引擎，只是入口不同。

fn main() {
    let mut args = std::env::args_os();
    let invoked_as = args.next().unwrap_or_default();
    if resilissh_lib::is_cli_invocation(&invoked_as) {
        let arguments = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
        std::process::exit(resiliss_core::cli::run(arguments));
    }
    resilissh_lib::run();
}
